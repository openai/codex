//! Copy and painting regressions over the shared source-backed text layout.

use super::TextLayout;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::adaptive_wrap_hyperlink_lines;
use crate::terminal_hyperlinks::prefix_hyperlink_lines;
use crate::text_selection::SelectionUnit;
use crate::wrapping::RtOptions;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Stylize;
use ratatui::text::Line;

#[test]
fn copying_wrapped_text_preserves_only_hard_newlines() {
    let layout = TextLayout::new(
        vec!["alpha beta gamma".into(), "  next line".into()],
        /*width*/ 10,
    );
    assert_eq!(layout.text(), "alpha beta gamma\n  next line");
    assert_eq!(
        (
            layout.position_at(/*row*/ 1, /*column*/ 0),
            layout.row_for_offset(/*offset*/ 11)
        ),
        (11, 1),
    );
    assert_eq!(
        &layout.text()[SelectionUnit::Line.range(layout.text(), /*offset*/ 12)],
        "alpha beta gamma\n"
    );

    // A commit tick can divide one logical code line across several history cells.
    let mut stream = crate::streaming::controller::StreamController::new(
        Some(7),
        std::path::Path::new("/"),
        crate::history_cell::HistoryRenderMode::Rich,
    );
    stream.push("```text\nalpha   beta\n\n界界界界界\nnext\n```\n");
    let mut cells: Vec<std::sync::Arc<dyn crate::history_cell::HistoryCell>> = Vec::new();
    while let Some(cell) = stream.on_commit_tick_batch(/*max_lines*/ 1).0 {
        cells.push(cell.into());
    }
    let expected = TextLayout::new(
        cells
            .iter()
            .flat_map(|cell| cell.transcript_hyperlink_lines(/*width*/ 9))
            .collect(),
        /*width*/ 9,
    );
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 9, /*height*/ 64,
    );
    let mut view = crate::transcript_view::TranscriptView::default();
    view.render(area, &mut Buffer::empty(area), &cells);
    view.begin_selection(&cells, /*column*/ 2, /*row*/ 0, /*clicks*/ 1);
    view.extend_selection(/*column*/ 8, /*row*/ 63);
    assert_eq!(view.selected_text(&cells).as_deref(), Some(expected.text()));
    // A streamed line can span cells without adding a hard line break.
    use crossterm::event::KeyCode;
    for (keys, expected) in [("gwY", "alpha   beta"), ("gwyj", "alpha   beta\n")] {
        let mut view = crate::transcript_view::TranscriptView::default();
        view.render(area, &mut Buffer::empty(area), &cells);
        assert!(view.begin_select_mode(&cells));
        let mut action = None;
        for key in keys.chars() {
            action = view.handle_key(KeyCode::Char(key).into(), &cells);
        }
        let Some(crate::transcript_view::ViewAction::Copy(text)) = action else {
            panic!("{keys} should copy the logical line");
        };
        assert_eq!(text, expected, "{keys}");
    }
}

#[test]
fn scrolled_plaintext_selection_matches_painted_tab_and_word_boundaries() {
    let layout = TextLayout::new(
        vec![
            "hidden".into(),
            "  A\tBCD".into(),
            "These few words will unfortunately not wrap nicely.".into(),
        ],
        /*width*/ 15,
    );
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 15, /*height*/ 3,
    );
    let mut buffer = Buffer::empty(area);
    layout.render(area, &mut buffer, /*start_row*/ 1);
    assert_eq!(buffer[(8, 0)].symbol(), "B");
    assert_eq!(buffer[(0, 2)].symbol(), "w");

    let visible = layout.visible_plaintext(/*start*/ 1, area.height);
    let start = visible.position_at(/*row*/ 0, /*column*/ 2);
    let end = visible.position_at(/*row*/ 2, /*column*/ 4);
    assert_eq!(&visible.text()[start..end], "A\tBCD\nThese few words will");
    assert_eq!(visible.text(), "  A\tBCD\nThese few words will");
}

#[test]
fn hit_testing_uses_graphemes_and_does_not_select_padding() {
    let layout = TextLayout::new(vec!["a界e\u{301}👩‍💻".into()], /*width*/ 12);
    assert_eq!(
        (0..12)
            .map(|column| layout.position_at(/*row*/ 0, column))
            .collect::<Vec<_>>(),
        vec![0, 1, 1, 4, 7, 7, 18, 18, 18, 18, 18, 18],
    );
    assert_eq!(
        &layout.text()[SelectionUnit::Word.range(layout.text(), /*offset*/ 4)],
        "e\u{301}"
    );
}

#[test]
fn visible_rows_preserve_styles_and_wrapped_hyperlinks() {
    let mut line = HyperlinkLine::new(Line::from("read ".green()));
    line.push_span("documentation".cyan(), Some("https://example.com/docs"));
    let layout = TextLayout::new(vec![line], /*width*/ 8);
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 8, /*height*/ 2,
    );
    let mut buffer = Buffer::empty(area);
    layout.render(area, &mut buffer, /*start_row*/ 1);
    assert_eq!(buffer[(0, 0)].fg, Color::Cyan);
    assert_eq!(
        buffer[(0, 0)].symbol(),
        "\x1b]8;;https://example.com/docs\x07d\x1b]8;;\x07",
    );
    assert_eq!(layout.position_at(/*row*/ 1, /*column*/ 0), 5);
}

#[test]
fn markdown_colors_keep_find_visible_when_the_heading_uses_all_emphasis() {
    use crate::history_cell::AgentMarkdownCell;
    use crate::history_cell::HistoryCell;
    use crate::render::highlight::resolve_theme_by_name;
    use crate::render::highlight::set_syntax_theme;
    use crate::terminal_palette::StdoutColorLevel;
    use crate::terminal_palette::with_test_palette_for_level;

    set_syntax_theme(resolve_theme_by_name("catppuccin-latte", /*codex_home*/ None).unwrap());
    with_test_palette_for_level(/*colors*/ None, StdoutColorLevel::Ansi256, || {
        for (source, query) in [
            ("# *Build* `make`", "m"),
            ("# *./script.sh [./script.sh](./script.sh)*", "script.sh"),
        ] {
            let reply = AgentMarkdownCell::new(source.into(), &std::env::temp_dir());
            let area = Rect::new(0, 0, 40, 1);
            let lines = reply.retained_hyperlink_lines(area.width, /*detailed*/ false);
            let layout = TextLayout::new(lines, area.width);
            let mut buf = Buffer::empty(area);
            layout.render(area, &mut buf, /*start_row*/ 0);
            let code = layout.column_for_offset(layout.text().rfind(query).unwrap());
            let cues = Modifier::REVERSED | Modifier::UNDERLINED;
            assert!(buf[(code, 0)].modifier.contains(cues));
            for (start, _) in layout.text().match_indices(query) {
                let mut found = buf.clone();
                let hit = start..start + query.len();
                layout.highlight(hit, area, &mut found, /*start_row*/ 0);
                let x = layout.column_for_offset(start);
                for column in x..x + query.len() as u16 {
                    assert_eq!(found[(column, 0)].modifier & cues, Modifier::REVERSED);
                }
                let next = x + query.len() as u16;
                assert_eq!(found[(next, 0)], buf[(next, 0)]);
            }
        }
    });
}

#[test]
fn selection_highlights_wide_graphemes_without_trailing_padding() {
    let layout = TextLayout::new(vec!["a界b".into()], /*width*/ 8);
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 8, /*height*/ 1,
    );
    let mut buffer = Buffer::empty(area);
    layout.render(area, &mut buffer, /*start_row*/ 0);
    layout.highlight(1..4, area, &mut buffer, /*start_row*/ 0);
    assert_eq!(
        (0..8)
            .map(|column| buffer[(column, 0)].modifier.contains(Modifier::REVERSED))
            .collect::<Vec<_>>(),
        vec![false, true, true, false, false, false, false, false],
    );
}

#[test]
fn selected_newlines_respect_wrapping_and_synthetic_rows() {
    for (width, expected) in [(8, vec![(6, 5)]), (4, vec![])] {
        let layout = TextLayout::new(
            vec!["".into(), "alpha beta  ".into(), "".into(), "界".into()],
            width,
        )
        .with_disclosure_control_at("details".into(), /*source_offset*/ 0)
        .with_leading_separator();
        let area = Rect::new(/*x*/ 2, /*y*/ 1, width, /*height*/ 9);
        let mut buffer = Buffer::empty(area);
        layout.render(area, &mut buffer, /*start_row*/ 0);
        for range in [0..1, 13..15] {
            layout.highlight_selection(
                range,
                /*next*/ None,
                area,
                &mut buffer,
                /*start_row*/ 0,
            );
        }
        assert_eq!(
            (area.top()..area.bottom())
                .flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)))
                .filter(|&(x, y)| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
                .collect::<Vec<_>>(),
            expected,
        );
    }
}

#[test]
fn offsets_can_reach_rows_after_u16_limit() {
    let layout = TextLayout::new(vec!["x".repeat(/*n*/ 65_538).into()], /*width*/ 1);
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 1, /*height*/ 1,
    );
    let mut buffer = Buffer::empty(area);
    layout.render(area, &mut buffer, /*start_row*/ 65_537);
    assert_eq!(
        (
            layout.row_count(),
            layout.row_for_offset(/*offset*/ 65_537),
            layout.position_at(/*row*/ 65_537, /*column*/ 0),
            buffer[(0, 0)].symbol(),
        ),
        (65_538, 65_537, 65_537, "x"),
    );
}

#[test]
fn aligned_text_excludes_synthetic_leading_columns() {
    let mut line = HyperlinkLine::new(Line::default().right_aligned());
    line.push_span("wide".into(), Some("https://example.com"));
    let layout = TextLayout::new(vec![line], /*width*/ 8);
    assert_eq!(
        layout.reader_link_at(/*row*/ 0, /*column*/ 3, /*documents*/ false),
        None
    );
    assert_eq!(
        layout
            .reader_link_at(/*row*/ 0, /*column*/ 4, /*documents*/ false)
            .map(crate::terminal_hyperlinks::ReaderLink::into_destination)
            .as_deref(),
        Some("https://example.com")
    );
    assert_eq!(
        (0..8)
            .map(|column| layout.position_at(/*row*/ 0, column))
            .collect::<Vec<_>>(),
        vec![0, 0, 0, 0, 0, 1, 2, 3],
    );
}

#[test]
fn empty_logical_lines_keep_their_hard_breaks() {
    let layout = TextLayout::new(vec!["".into(), "text".into(), "".into()], /*width*/ 10);
    assert_eq!(
        (
            layout.text(),
            layout.row_count(),
            SelectionUnit::Line.range(layout.text(), /*offset*/ 0),
            SelectionUnit::Line.range(layout.text(), /*offset*/ 5)
        ),
        ("\ntext\n", 3, 0..1, 1..6),
    );
}

#[test]
fn source_provenance_preserves_spaces_and_excludes_gutters() {
    let source = "alpha   beta gamma";
    let lines = adaptive_wrap_hyperlink_lines(&[source.into()], RtOptions::new(/*width*/ 10));
    let lines = prefix_hyperlink_lines(lines, "› ".bold(), "  ".into());
    let layout = TextLayout::new(lines, /*width*/ 12);
    assert_eq!(layout.text(), source);
    assert_eq!(layout.position_at(/*row*/ 0, /*column*/ 0), 0);
    assert_eq!(layout.position_at(/*row*/ 0, /*column*/ 2), 0);
    assert_eq!(layout.column_for_offset(/*offset*/ 0), 2);
}

#[test]
fn selected_revision_rewraps_both_directions_with_styles_and_indents() {
    let mut source = HyperlinkLine::new(Line::from("alpha ".green()));
    source.push_span("beta gamma".cyan(), Some("https://example.com"));
    let lines = adaptive_wrap_hyperlink_lines(
        &[source],
        RtOptions::new(/*width*/ 10)
            .initial_indent("› ".into())
            .subsequent_indent("  ".into()),
    );
    let narrow = TextLayout::new(lines, /*width*/ 10);
    let wide = narrow.rewrap(/*width*/ 24);
    let restored = wide.rewrap(/*width*/ 10);
    assert_eq!(
        (
            narrow.text(),
            wide.text(),
            restored.text(),
            wide.row_count()
        ),
        (
            "alpha beta gamma",
            "alpha beta gamma",
            "alpha beta gamma",
            1
        ),
    );
    let narrow_area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 10, /*height*/ 3,
    );
    let mut original_buffer = Buffer::empty(narrow_area);
    let mut restored_buffer = Buffer::empty(narrow_area);
    narrow.render(narrow_area, &mut original_buffer, /*start_row*/ 0);
    restored.render(narrow_area, &mut restored_buffer, /*start_row*/ 0);
    assert_eq!(restored_buffer, original_buffer);
    assert_eq!(
        wide.reader_link_at(/*row*/ 0, /*column*/ 8, /*documents*/ false)
            .map(crate::terminal_hyperlinks::ReaderLink::into_destination)
            .as_deref(),
        Some("https://example.com")
    );
}

#[test]
fn partial_stream_fragment_does_not_copy_unseen_source_text() {
    let lines =
        adaptive_wrap_hyperlink_lines(&["alpha beta gamma".into()], RtOptions::new(/*width*/ 7));
    let first = TextLayout::new(vec![lines[0].clone()], /*width*/ 7);
    let last = TextLayout::new(vec![lines[2].clone()], /*width*/ 7);
    assert_eq!((first.text(), last.text()), ("alpha", "gamma"));
}

#[test]
fn narrow_wrapping_keeps_joined_emoji_whole() {
    let layout = TextLayout::new(vec!["👩‍💻x".into()], /*width*/ 2);
    assert_eq!(
        (
            layout.row_count(),
            layout.position_at(/*row*/ 1, /*column*/ 0)
        ),
        (2, 11),
    );
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 2, /*height*/ 2,
    );
    let mut buffer = Buffer::empty(area);
    layout.render(area, &mut buffer, /*start_row*/ 0);
    assert_eq!(buffer[(0, 0)].symbol(), "👩‍💻");
}

#[test]
fn fullscreen_markdown_keeps_a_fitting_url_on_one_row() {
    use crate::history_cell::AgentMarkdownCell;
    use crate::history_cell::HistoryCell;
    let cell = AgentMarkdownCell::new(
        "See the documentation at https://example.com/docs/reference.".into(),
        std::path::Path::new("."),
    );
    let layout = TextLayout::new(
        cell.retained_hyperlink_lines(/*width*/ 44, /*detailed*/ false),
        /*width*/ 44,
    );
    let rows = layout
        .rows
        .iter()
        .map(|row| row.line.line.to_string())
        .collect::<Vec<_>>();
    insta::assert_snapshot!(rows.join("\n"), @"
    • See the documentation at
      https://example.com/docs/reference.
    ");
}

#[test]
fn source_backed_markdown_copy_preserves_code_indentation() {
    use crate::history_cell::AgentMarkdownCell;
    use crate::history_cell::HistoryCell;
    let cell = AgentMarkdownCell::new(
        "first **paragraph** with words\n\n```rust\n    let value = 12;\n```".into(),
        std::path::Path::new("."),
    );
    let layout = TextLayout::new(
        cell.display_hyperlink_lines(/*width*/ 14),
        /*width*/ 14,
    );
    assert!(layout.text().contains("first paragraph with words"));
    assert!(layout.text().contains("    let value = 12;"));
    assert_eq!(layout.rewrap(/*width*/ 40).text(), layout.text());
}

#[test]
fn repeated_source_prefix_never_becomes_a_synthetic_indent() {
    let source = "x x x x x";
    let wrapped = adaptive_wrap_hyperlink_lines(
        &[HyperlinkLine::from(source)],
        RtOptions::new(/*width*/ 4)
            .initial_indent("x ".into())
            .subsequent_indent("x ".into()),
    );
    let layout = TextLayout::new(wrapped, /*width*/ 4);
    assert_eq!(layout.text(), source);
    assert_eq!(layout.rewrap(/*width*/ 12).text(), source);
}

#[test]
fn command_and_output_copy_preserve_hard_lines_across_resize() {
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::ExecCall;
    use crate::exec_cell::ExecCell;
    use crate::history_cell::HistoryCell;
    let command = "printf 'alpha beta gamma delta'";
    let output = "  output alpha beta gamma delta\nnext line";
    let cell = ExecCell::new(
        ExecCall {
            call_id: "copy-test".into(),
            command: vec!["bash".into(), "-lc".into(), command.into()],
            parsed: Vec::new(),
            output: Some(CommandOutput::new(/*exit_code*/ 0, output.into())),
            source: codex_app_server_protocol::CommandExecutionSource::Agent,
            start_time: None,
            duration: None,
            interaction_input: None,
        },
        /*animations_enabled*/ false,
    );
    let rendered = crate::terminal_palette::with_test_default_colors(
        crate::terminal_probe::DefaultColors {
            fg: (220, 220, 220),
            bg: (20, 20, 20),
        },
        || {
            [
                (
                    "compact_command_copy",
                    cell.display_hyperlink_lines(/*width*/ 32),
                ),
                (
                    "detailed_command_copy",
                    cell.transcript_hyperlink_lines(/*width*/ 32),
                ),
            ]
        },
    );
    for (name, lines) in rendered {
        let layout = TextLayout::new(lines, /*width*/ 32);
        assert_eq!(layout.text(), format!("{command}\n{output}"));
        let narrow = layout.rewrap(/*width*/ 24);
        let wide = narrow.rewrap(/*width*/ 64);
        assert_eq!((narrow.text(), wide.text()), (layout.text(), layout.text()));
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 24, /*height*/ 8,
        );
        let mut buffer = Buffer::empty(area);
        narrow.render(area, &mut buffer, /*start_row*/ 0);
        insta::assert_snapshot!(name, format!("{buffer:?}"));
    }
}

#[test]
fn background_stdin_copy_preserves_indentation_and_newlines() {
    use crate::history_cell::HistoryCell;
    use crate::history_cell::UnifiedExecInteractionCell;
    let stdin = "    first long line of input\nnext";
    let cell = UnifiedExecInteractionCell::new(/*command_display*/ None, stdin.into());
    let layout = TextLayout::new(
        cell.transcript_hyperlink_lines(/*width*/ 24),
        /*width*/ 24,
    );
    assert!(layout.text().ends_with(stdin));
    assert_eq!(layout.rewrap(/*width*/ 48).text(), layout.text());
}

#[test]
fn rendered_markdown_file_targets_are_only_interactive_in_the_workspace() {
    let markdown = "[Guide](./guide.md)\n\n| File |\n| --- |\n| [Notes](./notes.md) |";
    let lines = crate::markdown_render::render_markdown_lines_with_width_and_cwd(
        markdown,
        Some(40),
        /*cwd*/ None,
    );
    assert!(
        lines
            .iter()
            .flat_map(|line| &line.hyperlinks)
            .all(|link| link.terminal_destination().is_none())
    );
    let layout = TextLayout::new(lines, /*width*/ 40);
    let destinations = |documents| {
        let layout = &layout;
        (0..layout.row_count())
            .flat_map(|row| {
                (0..40).filter_map(move |column| {
                    layout
                        .reader_link_at(row, column, documents)
                        .map(crate::terminal_hyperlinks::ReaderLink::into_destination)
                })
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(destinations(false), std::collections::BTreeSet::new());
    assert_eq!(
        destinations(true),
        ["./guide.md".to_owned(), "./notes.md".to_owned()].into()
    );
}

#[test]
fn document_link_navigation_preserves_occurrences_across_wraps() {
    let markdown = "[first **link** wraps](./guide.md) [second link](./guide.md)";
    for width in [10_u16, 17, 100] {
        let lines = crate::markdown_render::render_markdown_lines_with_width_cwd_and_hidden_link_destinations(
            markdown,
            Some(usize::from(width)),
            /*cwd*/ None,
            &crate::markdown_render::hide_reader_link_destination,
        );
        let layout = TextLayout::new(lines, width);
        let links = layout
            .document_links()
            .into_iter()
            .map(|(ranges, _)| {
                ranges
                    .into_iter()
                    .map(|range| &layout.text()[range])
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>();
        assert_eq!(links, ["first link wraps", "second link"]);
    }
}

#[test]
fn rtl_transcript_reflow_keeps_link_hits_highlights_and_copy_logical() {
    use crate::terminal_hyperlinks::TerminalHyperlink;
    use crate::terminal_hyperlinks::bidi;

    let text = "سَلَام file.rs 123 «بكم»";
    let mut line = HyperlinkLine::from(text);
    // The link crosses a direction change and occupies two separate visual ranges.
    let destination = "https://example.org";
    line.hyperlinks
        .push(TerminalHyperlink::web(2..9, destination.into()));
    let tabbed = "\tשלום עולם";
    let mut lines = prefix_hyperlink_lines(vec![line, tabbed.into()], "• ".dim(), "  ".into());
    bidi::prepare_message(&mut lines);
    bidi::resolve_paragraphs(&mut lines);
    let wide = TextLayout::new(lines, /*width*/ 40);
    let narrow = wide.rewrap(/*width*/ 12);
    let mut snapshots = Vec::new();
    for layout in [&wide, &narrow] {
        assert_eq!(layout.text(), format!("{text}\n{tabbed}"));
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            layout.width,
            layout.row_count() as u16,
        );
        let mut buf = Buffer::empty(area);
        layout.render(area, &mut buf, /*start_row*/ 0);
        let range = text.find('ا').unwrap()..text.find('.').unwrap();
        layout.highlight(range.clone(), area, &mut buf, /*start_row*/ 0);
        for (row, line) in layout.rows.iter().enumerate() {
            let mut rendered = String::new();
            for col in 0..area.width {
                let cell = &buf[(col, row as u16)];
                let offset = layout.cursor_position_at(row, col);
                let linked = range.contains(&offset)
                    && col >= 2
                    && usize::from(col) < line.painted_line().width();
                assert_eq!(layout.raw_link_at(row, col).is_some(), linked);
                assert_eq!(cell.modifier.contains(Modifier::REVERSED), linked);
                if linked {
                    assert_eq!(layout.column_for_offset(offset), col);
                    assert!(cell.symbol().contains(destination));
                }
                rendered.push_str(&crate::terminal_hyperlinks::strip_osc8(cell.symbol()));
            }
            snapshots.push(rendered.trim_end().to_string());
        }
    }
    insta::assert_snapshot!(snapshots.join("\n"));
}

#[test]
fn rtl_transcript_preserves_command_boundaries() {
    use crate::terminal_hyperlinks::bidi;
    let paint = |command: &'static str| {
        let mut lines = prefix_hyperlink_lines(vec![command.into()], "".into(), "".into());
        bidi::prepare_message(&mut lines);
        bidi::paint_rows(&mut lines, /*width*/ 80);
        lines[0].line.to_string()
    };
    assert_eq!(
        paint(": שלום https://example.org/?x=1&make"),
        ": םולש https://example.org/?x=1&make"
    );
    for command in [
        "echo SAFE \u{2067}שלום printf PWNED\u{2069}\u{200f}",
        ": \u{070f} שלום printf PWNED",
        ": שלום; echo SAFE; printf PWNED #",
        "שלום; echo SAFE; printf PWNED #",
        "שלום & calc.exe & עולם & ::",
        "שלום $(touch /tmp/PWNED)",
        "שלום https://example.org/?a=1&b=2 #",
        "שלום & https://example.org/#help",
        "שלום https://example.org/$name#help",
        "שלום #145C43 עולם",
    ] {
        assert_eq!(paint(command), command);
    }
    for markdown in [
        "שלום `#145C43 echo` עולם",
        "שלום `a&b` עולם",
        "./نص `#145C43` سلام :",
        "שמש `#145C43`",
        "שש קו`#abc` שש",
        "שש `#abc` \u{5b0}שש",
        "שמש `#145C43` שלום \u{5b0}.",
        "سلام `#145C43` صدى echo",
        "سلام `#145C43` هنا `أمر`",
        "سلام `#145C43` !!",
        "سلام `#145C43` صدى 123 .",
    ] {
        let mut lines = crate::markdown::render_markdown_for_viewport(markdown, /*width*/ 80);
        bidi::prepare_message(&mut lines);
        bidi::paint_rows(&mut lines, /*width*/ 80);
        assert_eq!(lines[0].line.to_string(), markdown.replace('`', ""));
    }
    for (markdown, width, row, expected) in [
        ("שמש `#145C43` עולם", 11, 0, "שמש #145C43"),
        ("שלום `#145C43` שמש", 11, 1, "#145C43 שמש"),
        ("אאאאאאאאאאא: ב `#abc` ש", 11, 1, ": ב #abc ש"),
        ("אבג `#145C43`. שמש", 7, 2, ". שמש"),
        ("אבג `#123456cd` בא", 7, 2, "cd בא"),
    ] {
        let mut lines = crate::markdown::render_markdown_for_viewport(markdown, width);
        bidi::prepare_message(&mut lines);
        bidi::resolve_paragraphs(&mut lines);
        let fragment = TextLayout::new(vec![lines[row].clone()], width);
        assert_eq!(fragment.rows[0].painted_line().line.to_string(), expected);
        bidi::paint_rows(&mut lines, usize::from(width));
        assert_eq!(lines[row].line.to_string(), expected);
    }
}
