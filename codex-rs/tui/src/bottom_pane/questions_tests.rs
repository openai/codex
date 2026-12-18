//! Question orchestration retains input buffers and renders pending-question summaries.
use super::*;
use codex_protocol::items::AsyncUserInputQuestion;
use itertools::Itertools as _;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc::unbounded_channel;

fn preview_pane(questions: &[AsyncUserInputQuestion]) -> BottomPane {
    let (tx, _rx) = unbounded_channel();
    let mut pane = super::tests::test_pane(AppEventSender::new(tx));
    pane.push_async_questions("first", questions);
    pane
}

#[test]
fn questions_flush_buffered_typing_and_record_activity() {
    let mut pane = preview_pane(&[AsyncUserInputQuestion {
        title: "Which way?".into(),
        options: None,
    }]);
    pane.question_editor().set_expanded(/*expanded*/ true);
    pane.handle_paste("pasted ".into());
    assert!(pane.last_composer_activity_at.is_some());
    pane.last_composer_activity_at = None;
    for ch in "answer".chars() {
        pane.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
    }
    assert!(pane.last_composer_activity_at.is_some());
    std::thread::sleep(paste_burst::PasteBurst::recommended_active_flush_delay());
    assert!(pane.flush_paste_burst_if_due());
    assert_eq!(
        pane.questions.as_ref().unwrap().composer.current_text(),
        "pasted answer"
    );
}

#[test]
fn collapsed_preview_keeps_the_draft_and_separates_queued_messages() {
    let first = format!(
        "**Which** `\x1b[31mrelease\x1b[0m` should we use\nfor [testing](https://example.com/{})?",
        "x".repeat(512),
    );
    let questions = [first.as_str(), "Why?", "When?"].map(|title| AsyncUserInputQuestion {
        title: title.into(),
        options: None,
    });
    let render = |pane: &BottomPane| {
        let area = Rect::new(0, 0, 48, pane.desired_height(/*width*/ 48));
        super::tests::render_snapshot(pane, area)
            .lines()
            .map(str::trim_end)
            .take_while_inclusive(|line| !line.starts_with('›'))
            .join("\n")
    };
    let mut pane = preview_pane(&questions[..1]);
    let single = render(&pane);
    assert!(
        pane.question_summary(ComposerRenderOptions {
            unfocused: true,
            ..Default::default()
        })
        .is_none()
    );
    pane.set_pending_input_preview(vec!["Run the tests".into()], vec![], vec![]);
    pane.handle_paste("Look at ".into());
    pane.attach_images([PathBuf::from("preview.png")]);
    pane.handle_key_event(KeyCode::Left.into());
    let draft = pane.composer.snapshot_draft();
    pane.push_async_questions("more", &questions[1..]);
    let batch_queued = render(&pane);
    assert_eq!(pane.composer.snapshot_draft(), draft);

    let config = toml::from_str("[chat]\nedit_queued_message = ['ctrl-x up']").unwrap();
    pane.set_keymap_bindings(&RuntimeKeymap::from_config(&config).unwrap());
    let editor = pane.question_editor();
    editor.set_expanded(/*expanded*/ true);
    editor.navigate(/*forward*/ true);
    editor.set_expanded(/*expanded*/ false);
    let summary = pane.question_summary(Default::default()).unwrap();
    let narrow = summary.lines(/*width*/ 18, usize::MAX).iter().join("\n");
    assert_eq!(
        summary.lines(/*width*/ 8, /*height*/ 3).iter().join("\n"),
        "2 of 3\nWhy?\n⌃x ↑"
    );
    insta::assert_snapshot!(
        "collapsed_questions_and_queue",
        format!("{single}\n\n{batch_queued}\n\n{narrow}")
    );
}

#[test]
fn collapsed_question_preview_shows_the_last_option_instead_of_a_single_remainder() {
    let choices = ["A", "B", "C", "D"].map(String::from);
    for (count, expected) in [
        (1, "  1. A"),
        (2, "  1. A\n  2. B"),
        (3, "  1. A\n  2. B\n  3. C"),
        (4, "  1. A\n  2. B\n     … 2 more options"),
    ] {
        let pane = preview_pane(&[AsyncUserInputQuestion {
            title: "Which?".into(),
            options: Some(choices[..count].to_vec()),
        }]);
        let summary = pane.question_summary(Default::default()).unwrap();
        let lines = summary.lines(/*width*/ 48, usize::MAX);
        assert_eq!(lines[3..lines.len() - 2].iter().join("\n"), expected);
        for height in 3..lines.len() {
            let clipped = summary.lines(/*width*/ 48, height);
            assert!(clipped.len() <= height);
            assert_eq!(clipped.last().unwrap().to_string(), "⇧← to answer");
            let choices = clipped[2..clipped.len() - 1].iter().join("\n");
            let group = if height >= 3 + count.min(3) {
                expected
            } else {
                ""
            };
            assert_eq!(choices.trim(), group.trim());
        }
    }
}

#[test]
fn collapsed_question_preview_ends_with_a_tinted_answer_hint() {
    let labels = ["Stable", "Beta", "Canary", "Dev", "Nightly"];
    let pane = preview_pane(&[AsyncUserInputQuestion {
        title: "Which release?".into(),
        options: Some(labels.map(String::from).to_vec()),
    }]);
    let summary = pane.question_summary(Default::default()).unwrap();
    insta::assert_snapshot!(
        "collapsed_question_choices",
        summary.lines(/*width*/ 48, usize::MAX).iter().join("\n")
    );
    for (fg, bg) in [
        ((0, 0, 0), (255, 255, 255)),
        ((221, 198, 169), (48, 40, 37)),
    ] {
        crate::terminal_palette::with_test_default_colors(
            crate::terminal_probe::DefaultColors { fg, bg },
            || {
                let gap = ComposerGap::default();
                let bottom = pane.as_renderable_with_options(ComposerRenderOptions {
                    composer_gap: Some(&gap),
                    ..Default::default()
                });
                let area = Rect::new(0, 0, 48, bottom.desired_height(/*width*/ 48));
                let mut buf = ratatui::buffer::Buffer::empty(area);
                bottom.render(area, &mut buf);
                let fill = buf[(2, 2)].bg;
                assert_ne!(fill, ratatui::style::Color::Reset);
                let row = |y| (0..area.width).map(|x| buf[(x, y)].symbol()).join("");
                assert_eq!(row(3).trim(), "Which release?");
                assert_eq!(row(7).trim(), "… 3 more options");
                assert!(row(8).trim().is_empty());
                assert_eq!(row(9).trim_end(), "  ⇧← to answer");
                for y in [1, 8, 9] {
                    assert!((0..area.width).all(|x| buf[(x, y)].bg == fill));
                }
                let hint = crate::footer_hint::shortcut("⇧←", "to answer");
                for (x, span) in [2, 5].into_iter().zip(hint.spans) {
                    let fg = crate::style::readable_color_on(span.style.fg.unwrap(), Some(fill));
                    assert_eq!(buf[(x, 9)].fg, fg);
                }
                assert_eq!(buf[(0, 10)].bg, crate::style::user_message_bg(bg));
                assert_ne!(buf[(0, 10)].bg, fill);
            },
        );
    }
}

#[test]
fn question_preview_is_a_bounded_markdown_summary() {
    use crate::markdown_render::question_preview;
    for (source, expected) in [
        (
            "Use <main> or <section>?\n\n<div>more</div>",
            "Use <main> or <section>?…",
        ),
        (
            "\x1b[31mUse\x1b[0m \x1b]8;;https://hidden\x1b\\Docs\x1b]8;;\x1b\\?",
            "Use Docs?",
        ),
        ("[](https://hidden)Read [this](https://hidden)", "Read this"),
        ("> 100 ms", "> 100 ms"),
        ("7. Retry", "7. Retry"),
        ("$a*b*c$", "$a*b*c$"),
        (r"\[\frac{x}{z}\]", r"\[\frac{x}{z}\]"),
        ("|x|\nshould be positive?", "|x| should be positive?"),
        (
            "Should `a | b` run\nbefore the backup?",
            "Should a | b run before the backup?",
        ),
        (
            "| [](https://hidden)Name | Size |\n|--:|--|\n| abc | 3 |",
            "Name | Size…",
        ),
        ("```sh\ncd repo\nmake test\n```", "cd repo…"),
        ("Use this?\n\n```sh\ncd repo\nmake test\n```", "Use this?…"),
    ] {
        assert_eq!(question_preview(source).to_string(), expected, "{source}");
    }
    let styled = question_preview("**A** *B* ~~C~~ `a  b`");
    assert_eq!(
        styled,
        Line::from(vec![
            "A".bold(),
            " ".into(),
            "B".italic(),
            " ".into(),
            "C".crossed_out(),
            " ".into(),
            "a  b".underlined()
        ])
    );
    let long = format!("a{}", "\u{301}".repeat(5000));
    assert!(question_preview(&long).to_string().len() < 4096);
    let link = format!("Which [guide](https://hidden/{long})?");
    assert_eq!(question_preview(&link).to_string(), "Which guide…");
}

#[test]
fn short_question_panes_preserve_activity_before_spacing() {
    let mut pane = preview_pane(&["Which way?", "Why?"].map(|title| AsyncUserInputQuestion {
        title: title.into(),
        options: None,
    }));
    let render = |pane: &BottomPane, rows| {
        let gap = ComposerGap::default();
        let bottom = pane.as_renderable_with_options(ComposerRenderOptions {
            composer_gap: Some(&gap),
            ..Default::default()
        });
        let height = pane.composer.desired_height(/*width*/ 48) + rows;
        super::tests::render_snapshot(&bottom, Rect::new(0, 0, 48, height))
            .lines()
            .take(usize::from(rows))
            .map(str::trim)
            .join("\n")
    };
    assert_eq!(render(&pane, 1), "Which way?");
    assert_eq!(render(&pane, 2), "Which way?\n⇧← to answer · 1 of 2");
    pane.set_inline_banner(Some(ActionableBanner {
        actions: vec![SelectionItem {
            name: "Keep working".into(),
            ..Default::default()
        }],
        ..Default::default()
    }));
    assert!(render(&pane, 1).contains("Keep working"));
    pane.set_task_running(/*running*/ true);
    pane.set_pending_thread_approvals(vec!["Robie".into()]);
    assert!(render(&pane, 1).contains("Working"));
    assert!(render(&pane, 7).contains("Approval needed"));
    pane.set_pending_input_preview(vec!["queued".into(); 12], vec![], vec![]);
    let clipped = render(&pane, 7);
    for text in [
        "Working",
        "Approval needed",
        "↳ queued",
        "Which way?",
        "⇧← to answer",
    ] {
        assert!(clipped.contains(text), "{clipped}");
    }
}
