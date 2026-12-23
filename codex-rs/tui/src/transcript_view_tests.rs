//! Viewport behavior and cache lifetime across scrolling, selection, and redraws.

use super::*;
use crate::history_cell::new_user_prompt;
use crate::motion::MotionMode;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

#[derive(Debug)]
struct TestCell {
    text: String,
    renders: Arc<AtomicUsize>,
}

impl HistoryCell for TestCell {
    fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
        self.renders.fetch_add(/*val*/ 1, Ordering::Relaxed);
        self.text
            .lines()
            .map(|line| line.to_owned().into())
            .collect()
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        self.display_lines(/*width*/ 80)
    }
}

pub(super) fn cell(text: impl Into<String>) -> Arc<dyn HistoryCell> {
    Arc::new(TestCell {
        text: text.into(),
        renders: Arc::default(),
    })
}

fn prompt(text: impl Into<String>) -> Arc<dyn HistoryCell> {
    Arc::new(new_user_prompt(
        text.into(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ))
}

pub(super) fn render(
    view: &mut TranscriptView,
    cells: &[Arc<dyn HistoryCell>],
    width: u16,
    height: u16,
) -> Buffer {
    let area = Rect::new(/*x*/ 0, /*y*/ 0, width, height);
    let mut buffer = Buffer::empty(area);
    view.render(area, &mut buffer, cells);
    buffer
}

pub(super) fn text(buffer: &Buffer) -> String {
    (buffer.area.top()..buffer.area.bottom())
        .map(|y| {
            (buffer.area.left()..buffer.area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn document_scroll_indicators_use_visible_rows_without_laying_out_the_tail() {
    let tail_renders = Arc::<AtomicUsize>::default();
    let cells = vec![
        cell("first\nsecond\nthird\nfourth\nfifth"),
        Arc::new(TestCell {
            text: "last line wraps across several rows".into(),
            renders: Arc::clone(&tail_renders),
        }) as Arc<dyn HistoryCell>,
    ];
    let mut view = TranscriptView::default();
    view.jump_to_offset(&cells, /*offset*/ 0);
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 12, /*height*/ 3,
    );
    let viewport = Rect { width: 11, ..area };
    let mut buffer = Buffer::empty(area);
    for _ in 0..3 {
        view.render_document(viewport, &mut buffer, &cells, &[], /*target*/ None);
        view.paint_document_scroll_indicators(area, &mut buffer, &cells);
        assert_eq!(
            [buffer[(11, 0)].symbol(), buffer[(11, 2)].symbol()],
            [" ", "↓"]
        );
    }
    assert_eq!(tail_renders.load(Ordering::Relaxed), 0);

    // The first chunk ends exactly at the viewport edge, but another chunk follows.
    view.jump_to_offset(&cells, "first\nsecond\n".len());
    buffer.reset();
    view.render_document(viewport, &mut buffer, &cells, &[], /*target*/ None);
    view.paint_document_scroll_indicators(area, &mut buffer, &cells);
    assert_eq!(
        [buffer[(11, 0)].symbol(), buffer[(11, 2)].symbol()],
        ["↑", "↓"]
    );
    assert_eq!(tail_renders.load(Ordering::Relaxed), 0);

    view.jump_to_latest();
    buffer.reset();
    view.render_document(viewport, &mut buffer, &cells, &[], /*target*/ None);
    view.paint_document_scroll_indicators(area, &mut buffer, &cells);
    assert_eq!(
        [buffer[(11, 0)].symbol(), buffer[(11, 2)].symbol()],
        ["↑", " "]
    );
}

#[test]
fn consecutive_user_prompts_share_one_background_block() {
    use crate::history_cell::AgentMessageCell;
    use crate::history_cell::new_spoken_user_prompt;
    use codex_protocol::user_input::TextElement;

    let cells: Vec<Arc<dyn HistoryCell>> = vec![
        prompt("First steering message"),
        prompt("Second steering message"),
        Arc::new(AgentMessageCell::new(
            vec!["Assistant response".into()],
            /*is_first_line*/ true,
        )),
        Arc::new(new_spoken_user_prompt(String::new())),
        Arc::new(new_user_prompt(
            "   ".into(),
            vec![TextElement::new((0..3).into(), Some("   ".into()))],
            Vec::new(),
            Vec::new(),
        )),
        prompt("Later user message"),
    ];
    crate::terminal_palette::with_test_default_colors(
        crate::terminal_probe::DefaultColors {
            fg: (235, 235, 235),
            bg: (18, 20, 30),
        },
        || {
            let mut view = TranscriptView::default();
            let buffer = render(&mut view, &cells, /*width*/ 32, /*height*/ 12);
            insta::assert_snapshot!(
                "consecutive_user_prompts_share_one_background_block",
                format!("{buffer:?}")
            );
        },
    );
}

#[test]
fn prompt_adjacency_uses_cached_retained_presentations() {
    let renders = Arc::new(AtomicUsize::new(0));
    let cells: Vec<Arc<dyn HistoryCell>> = vec![
        Arc::new(TestCell {
            text: "response".into(),
            renders: Arc::clone(&renders),
        }),
        prompt("steering"),
    ];
    let mut view = TranscriptView::default();

    view.current_layout(&cells, /*index*/ 1);
    view.current_layout(&cells, /*index*/ 1);

    assert_eq!(renders.load(Ordering::Relaxed), 1);
}

#[test]
fn joined_prompt_preserves_source_offsets_across_rewrap() {
    let cells = vec![prompt("older"), prompt("one\n\ntwo")];
    let mut view = TranscriptView::default();
    let unjoined = [Arc::clone(&cells[1])];
    let source = view
        .current_layout(&unjoined, /*index*/ 0)
        .unwrap()
        .text()
        .to_owned();
    let joined = view.current_layout(&cells, /*index*/ 1).unwrap();

    assert_eq!(
        (joined.text(), joined.rewrap(/*width*/ 8).text()),
        (source.as_str(), source.as_str())
    );
}

#[test]
fn detailed_only_reasoning_separates_user_prompts() {
    use crate::history_cell::ReasoningSummaryCell;
    use std::path::Path;

    let cells: Vec<Arc<dyn HistoryCell>> = vec![
        prompt("first"),
        Arc::new(ReasoningSummaryCell::new(
            "Reasoning".into(),
            "visible detail".into(),
            Path::new("."),
            /*transcript_only*/ true,
        )),
        prompt("second"),
    ];
    let mut detailed = TranscriptView {
        detailed: true,
        ..TranscriptView::default()
    };
    assert!(
        detailed
            .current_layout(&cells, /*index*/ 2)
            .unwrap()
            .separated
    );

    let mut compact = TranscriptView::default();
    assert!(
        !compact
            .entry_layout(&cells, /*index*/ 2, /*full_content*/ true)
            .unwrap()
            .separated
    );
}

#[test]
fn page_keys_follow_pager_scroll_bindings() {
    let cells = [cell(
        (1..=30)
            .map(|row| format!("row {row}\n"))
            .collect::<String>(),
    )];
    let mut frames = Vec::new();
    for (label, pager, rows) in [
        ("default", serde_json::json!({}), 7),
        (
            "half page",
            serde_json::json!({
                "page_up": [], "page_down": [],
                "half_page_up": "page-up", "half_page_down": "page-down"
            }),
            4,
        ),
        (
            "single row",
            serde_json::json!({
                "page_up": [], "page_down": [],
                "scroll_up": "page-up", "scroll_down": "page-down"
            }),
            1,
        ),
        (
            "unbound",
            serde_json::json!({"page_up": [], "page_down": []}),
            0,
        ),
    ] {
        let config = serde_json::from_value(serde_json::json!({"pager": pager})).unwrap();
        let keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
        let mut view = TranscriptView::default();
        view.set_keymap_bindings(&keymap);
        let pre_scroll = render(&mut view, &cells, /*width*/ 20, /*height*/ 8);
        assert_eq!(
            view.handle_key(KeyCode::PageUp.into(), &cells).is_some(),
            rows != 0
        );
        let scrolled = render(&mut view, &cells, /*width*/ 20, /*height*/ 8);
        let mut expected = TranscriptView::default();
        render(&mut expected, &cells, /*width*/ 20, /*height*/ 8);
        expected.scroll(&cells, -rows);
        assert_eq!(
            scrolled,
            render(&mut expected, &cells, /*width*/ 20, /*height*/ 8)
        );
        frames.push(format!("{label}\n{}", text(&scrolled)));
        assert_eq!(
            view.handle_key(KeyCode::PageDown.into(), &cells).is_some(),
            rows != 0
        );
        assert_eq!(
            render(&mut view, &cells, /*width*/ 20, /*height*/ 8),
            pre_scroll
        );
        for key in [
            KeyCode::Char('j').into(),
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        ] {
            assert!(view.handle_key(key, &cells).is_none());
        }
    }
    insta::assert_snapshot!(
        "page_keys_follow_pager_scroll_bindings",
        frames.join("\n\n")
    );
}

#[test]
fn terminal_output_disclosure_follows_live_history_and_keymap() {
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::new_active_exec_command;
    use crate::keymap::RuntimeKeymap;
    use codex_app_server_protocol::CommandExecutionSource;

    let mut cell = new_active_exec_command(
        "output-test".into(),
        vec!["echo".into()],
        Vec::new(),
        CommandExecutionSource::Agent,
        /*interaction_input*/ None,
        /*animations_enabled*/ false,
    );
    cell.complete_call(
        "output-test",
        CommandOutput::new(/*exit_code*/ 0, "1\n2\n3\n4\n5\n6\n7\n8\n".into()),
        std::time::Duration::ZERO,
    );
    let cell: Arc<dyn HistoryCell> = Arc::new(cell);
    let mut view = TranscriptView::default();
    view.sync_live_activity(&[], cell.activity_ids());
    view.sync_live_activity_tail(
        /*width*/ 72,
        /*key*/ None,
        /*expanded*/ false,
        |width| {
            Some(ActivityTranscriptLines {
                activity: cell.compact_hyperlink_lines(width),
                auxiliary: Vec::new(),
                disclosure: cell.activity_disclosure(width),
            })
        },
    );
    let live = text(&render(
        &mut view,
        &[],
        /*width*/ 72,
        /*height*/ 6,
    ));
    let cells = [cell];
    view.sync_live_activity(&cells, Vec::new());
    view.sync_live_tail(/*width*/ 72, /*key*/ None, |_| None);
    let committed = text(&render(
        &mut view, &cells, /*width*/ 72, /*height*/ 6,
    ));
    assert_eq!(live, committed);
    let hint = " (⌃t to expand)";
    assert!(live.contains(&format!("+ 5 lines{hint}")));
    // Check where the hint is visible, so the copy/search exclusion cannot pass vacuously.
    assert!(
        !view
            .layout(&cells, /*index*/ 0)
            .unwrap()
            .text()
            .contains(hint)
    );
    // Warm layouts must follow config changes, including chords and disabling the action.
    for (configured, expected) in [
        (serde_json::json!("f12"), " (f12 to expand)"),
        (serde_json::json!("ctrl-x t"), " (⌃x t to expand)"),
        (serde_json::json!([]), ""),
    ] {
        let config = serde_json::from_value(serde_json::json!({
            "global": {"open_transcript": configured}
        }))
        .unwrap();
        let keymap = RuntimeKeymap::from_config(&config).unwrap();
        view.set_keymap_bindings(&keymap);
        assert_eq!(
            text(&render(
                &mut view, &cells, /*width*/ 72, /*height*/ 6,
            )),
            live.replace(hint, expected),
        );
    }
}

#[test]
fn terminal_output_disclosure_counts_only_revealable_lines() {
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::new_active_exec_command;
    use codex_app_server_protocol::CommandExecutionSource;

    let mut frames = Vec::new();
    for (name, command, output, width, streamed) in [
        ("three visible", "echo", "a\nb\nc\n".to_owned(), 64, false),
        ("one hidden", "echo", "a\nb\nc\nd\n".to_owned(), 64, false),
        (
            "clipped line",
            "echo",
            "abcdefghijklmnopqrstuvwxyz\n".to_owned(),
            20,
            false,
        ),
        ("command only", "echo a\necho b", String::new(), 64, false),
        (
            "storage truncated",
            "echo",
            "x\n".repeat(/*n*/ 530_000),
            64,
            true,
        ),
    ] {
        let mut cell = new_active_exec_command(
            "output-test".into(),
            vec!["sh".into(), "-c".into(), command.into()],
            Vec::new(),
            CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        );
        if streamed {
            cell.append_output("output-test", &output);
        } else {
            cell.complete_call(
                "output-test",
                CommandOutput::new(/*exit_code*/ 0, output),
                std::time::Duration::from_secs(/*secs*/ 1),
            );
        }
        let cells: [Arc<dyn HistoryCell>; 1] = [Arc::new(cell)];
        frames.push(format!(
            "{name}\n{}",
            text(&render(
                &mut TranscriptView::default(),
                &cells,
                width,
                /*height*/ 6,
            ))
            .trim_end()
        ));
    }
    insta::assert_snapshot!(frames.join("\n\n"));
}

#[test]
fn startup_warning_keeps_first_visible_header_in_place() {
    let header: Arc<dyn HistoryCell> =
        Arc::new(crate::history_cell::SessionHeaderHistoryCell::new(
            "gpt-test".into(),
            /*reasoning_effort*/ None,
            crate::test_support::test_path_buf("/project"),
            "test",
        ));
    let mut view = TranscriptView::default();
    view.sync_live_tail(/*width*/ 80, /*key*/ None, |width| {
        Some(header.compact_hyperlink_lines(width))
    });
    let mut cells = Vec::new();
    let before = render(&mut view, &cells, /*width*/ 80, /*height*/ 24);
    cells.push(Arc::new(crate::history_cell::StartupWarningsCell::new(vec![
        "Skill manifest is invalid.".into(),
    ])) as Arc<dyn HistoryCell>);
    assert_eq!(
        render(&mut view, &cells, /*width*/ 80, /*height*/ 24),
        before
    );
    view.sync_live_tail(/*width*/ 80, /*key*/ None, |_| None);
    cells.insert(/*index*/ 0, header);
    assert_eq!(
        render(&mut view, &cells, /*width*/ 80, /*height*/ 24),
        before
    );
    assert_eq!(crate::history_cell::warning_count(&cells), 1);
}

#[test]
fn hidden_initial_entries_do_not_add_a_separator_but_visible_entries_do() {
    let cells = vec![cell(""), cell(""), cell("First"), cell(""), cell("Second")];
    let mut view = TranscriptView::default();
    view.sync_live_tail(
        /*width*/ 20,
        /*key*/ None,
        |_| Some(vec![HyperlinkLine::from("Live")]),
    );
    let frame = render(&mut view, &cells, /*width*/ 20, /*height*/ 5);
    insta::assert_snapshot!(text(&frame), @"
    First

    Second

    Live
    ");
    // Scrolling past the first visible entry must stop at its content, not its separator.
    view.scroll(&cells, /*rows*/ -100);
    assert_eq!(render(&mut view, &cells, /*width*/ 20, /*height*/ 5), frame);
}

pub(super) fn chat(view: &mut TranscriptView, cells: &[Arc<dyn HistoryCell>], rows: u16) -> Buffer {
    let area = Rect::new(/*x*/ 0, /*y*/ 0, /*width*/ 20, rows);
    let mut buffer = Buffer::empty(area);
    view.render_with_turn_tip_space(area, &mut buffer, cells, /*tip*/ None);
    buffer
}

pub(super) fn partial_chat(cells: &[Arc<dyn HistoryCell>], rows: u16) -> (TranscriptView, Buffer) {
    let mut view = TranscriptView {
        history: TranscriptHistoryState::Partial,
        ..TranscriptView::default()
    };
    let frame = chat(&mut view, cells, rows);
    (view, frame)
}

#[test]
fn partial_history_fills_upward_above_the_live_tail() {
    let mut cells = vec![cell(""), cell("Recent")];
    let mut view = TranscriptView::default();
    let tail = |text: &'static str| move |_| Some(vec![HyperlinkLine::from(text)]);
    view.sync_live_tail(/*width*/ 20, /*key*/ None, tail("Live"));
    view.history = TranscriptHistoryState::Partial;
    let partial = chat(&mut view, &cells, /*rows*/ 6);
    assert!(view.remaining_area().is_empty());
    insta::assert_debug_snapshot!(text(&partial), @r#""\n\n\nRecent\n\nLive""#);
    view.scroll(&cells, /*rows*/ -1);
    view.sync_live_tail(/*width*/ 20, /*key*/ None, tail("New"));
    assert_eq!(chat(&mut view, &cells, /*rows*/ 6), partial);
    view.scroll(&cells, /*rows*/ -1);
    view.begin_search();
    let mut small = chat(&mut view, &cells, /*rows*/ 3);
    cells.insert(/*index*/ 0, cell("Earlier"));
    view.history_page_loaded(&cells, 0..1, /*inserted_images*/ None);
    view.cancel_search();
    view.render_passive(small.area, &mut small, &cells, /*inset*/ 0);
    let mut loading = chat(&mut view, &cells, /*rows*/ 6);
    assert_eq!(text(&loading), "\nEarlier\n\nRecent\n\nLive");
    view.jump_to_latest();
    view.render_passive(loading.area, &mut loading, &cells, /*inset*/ 1);
    assert_eq!(text(&loading), "Earlier\n\nRecent\n\nNew\n");
    view.history = TranscriptHistoryState::Complete;
    assert_eq!(chat(&mut view, &cells, /*rows*/ 6), loading);
}

#[test]
fn partial_history_removes_hidden_prompts_while_paused() {
    let mut cells = vec![cell("context"), prompt("internal"), cell("reply")];
    let (mut view, before) = partial_chat(&cells, /*rows*/ 10);
    assert!(text(&before).contains("internal"));
    view.scroll(&cells, /*rows*/ -1);
    view.hide_prompts(&cells, &[1], |_| vec![1]);
    cells.remove(/*index*/ 1);
    view.restart_search();
    view.history_loaded(&cells, 0..0);
    cells.insert(/*index*/ 0, cell("Earlier"));
    view.history_page_loaded(&cells, 0..1, /*inserted_images*/ None);
    let frame = chat(&mut view, &cells, /*rows*/ 10);
    assert!(!view.is_following());
    insta::assert_debug_snapshot!(text(&frame), @r#""\n\n\n\n\nEarlier\n\ncontext\n\nreply""#);
}

#[test]
fn reading_survives_prepend_and_new_output_then_returns_to_latest() {
    let mut cells = vec![cell("older\nline two"), cell("current\nlast line")];
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 20, /*height*/ 3);
    view.scroll(&cells, /*rows*/ -2);
    let before = text(&render(
        &mut view, &cells, /*width*/ 20, /*height*/ 3,
    ));
    cells.insert(/*index*/ 0, cell("loaded from history"));
    cells.push(cell("new output"));
    assert_eq!(
        text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 3
        )),
        before
    );
    view.jump_to_latest();
    insta::assert_snapshot!(text(&render(&mut view, &cells, /*width*/ 20, /*height*/ 3)), @"
    last line

    new output
    ");
}

#[test]
fn prepending_history_updates_pagination_position_before_the_next_frame() {
    let mut cells = vec![cell("current first"), cell("current last")];
    let mut view = TranscriptView::default();
    view.jump_to_entry(&cells, /*index*/ 0);
    assert!(view.near_start(&cells));
    cells.remove(/*index*/ 0);
    view.history_loaded(&cells, 0..0);
    let earlier = (0..100)
        .map(|index| cell(format!("earlier {index}")))
        .collect::<Vec<_>>();
    cells.splice(0..0, earlier);
    view.history_loaded(&cells, 0..100);
    assert!(!view.needs_history(&cells));
    let Position::Reading(anchor) = view.position else {
        panic!("reading anchor");
    };
    assert_eq!(
        (anchor.key, anchor.index),
        (EntryKey::cell(&cells[100]), 100)
    );
}

#[tokio::test(start_paused = true)]
async fn scrolling_into_a_pending_page_holds_the_first_message_then_reveals_older_rows() {
    let lineage = crate::history_cell::ForkedThreadHistoryCell(
        crate::history_cell::PlainHistoryCell::new(vec!["Forked thread".into()]),
    );
    let current = cell("Current\nNext\nThird\nFourth\nFifth\nLast");
    let mut cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(lineage), current];
    let mut view = TranscriptView {
        history: TranscriptHistoryState::LoadingOlder,
        ..TranscriptView::default()
    };
    let draw = |view: &mut TranscriptView, cells: &[_]| {
        view.sync_turn_details(cells, /*enabled*/ true, /*active*/ None);
        text(&render(view, cells, /*width*/ 35, /*height*/ 6))
    };
    draw(&mut view, &cells);
    view.scroll(&cells, /*rows*/ -2);
    let compact = render(&mut view, &cells, /*width*/ 25, /*height*/ 4);
    assert_eq!(
        text(&compact),
        "Loading earlier messages…\nCurrent\nNext\nThird"
    );
    let frame = render(&mut view, &cells, /*width*/ 35, /*height*/ 6);
    let waiting = text(&frame);
    insta::assert_snapshot!(waiting, @"
    ┌─────────────────────────────────┐
    │    Loading earlier messages…    │
    └─────────────────────────────────┘
    Current
    Next
    Third
    ");
    let dim = |point: (u16, u16)| {
        frame[point]
            .modifier
            .contains(ratatui::style::Modifier::DIM)
    };
    assert!(dim((0, 0)) && dim((5, 1)) && !dim((0, 3)));
    for _ in 0..3 {
        view.scroll(&cells, /*rows*/ -1);
        assert_eq!(draw(&mut view, &cells), waiting);
    }
    // The six searches above Current occupy one row on screen.
    for id in 1..=6 {
        let search = crate::history_cell::new_web_search_call(
            id.to_string(),
            String::new(),
            codex_app_server_protocol::WebSearchAction::Other,
        );
        cells.insert(id, Arc::new(search));
    }
    cells.insert(/*index*/ 1, cell("1\n2\n3\n4\n5\n6\n7"));
    view.history_loaded(&cells, 1..8);
    view.history = TranscriptHistoryState::Partial;
    view.reveal_older_page(&cells, 1..8, MotionMode::Animated, /*active*/ None);
    view.scroll(&cells, /*rows*/ -1);
    assert_eq!(draw(&mut view, &cells), "\n\n\nCurrent\nNext\nThird");
    assert!(view.advance_history_scroll(&cells));
    let first = draw(&mut view, &cells);
    let group = first.lines().nth(1).unwrap();
    assert!(group.contains("6 tool calls"));
    assert_eq!(first, format!("7\n{group}\n\nCurrent\nNext\nThird"));
    tokio::time::advance(std::time::Duration::from_millis(/*millis*/ 120)).await;
    assert!(view.advance_history_scroll(&cells));
    let middle = draw(&mut view, &cells);
    assert_eq!(middle, format!("5\n6\n7\n{group}\n\nCurrent"));
    assert!(!view.needs_history(&cells));
    tokio::time::advance(std::time::Duration::from_millis(/*millis*/ 120)).await;
    assert!(!view.advance_history_scroll(&cells));
    assert_eq!(draw(&mut view, &cells), "1\n2\n3\n4\n5\n6");
    view.begin_search();
    view.paste_search("Forked thread");
    while view.advance_search(&cells) {}
    assert!(draw(&mut view, &cells).contains("Forked thread"));
}

#[test]
fn prefetch_and_interrupting_a_wait_preserve_the_reading_anchor() {
    for action in ["prefetch", "scroll down", "select"] {
        let mut cells = vec![cell("Alpha\nB\nC\nD\nE\nF")];
        let (mut view, _) = partial_chat(&cells, /*rows*/ 3);
        view.history = TranscriptHistoryState::LoadingOlder;
        view.scroll(&cells, if action == "prefetch" { -1 } else { -3 });
        let waiting = chat(&mut view, &cells, /*rows*/ 3);
        if action == "scroll down" {
            assert!(text(&waiting).contains("Loading…"));
            view.scroll(&cells, /*rows*/ 1);
        } else if action == "select" {
            view.begin_selection(&cells, /*column*/ 0, /*row*/ 1, /*clicks*/ 1);
            assert_eq!(chat(&mut view, &cells, /*rows*/ 3), waiting);
        }
        let before = chat(&mut view, &cells, /*rows*/ 3);
        cells.insert(/*index*/ 0, cell("Earlier\nMessages"));
        view.history_loaded(&cells, 0..1);
        view.history = TranscriptHistoryState::Complete;
        view.reveal_older_page(&cells, 0..1, MotionMode::Reduced, /*active*/ None);
        let after = chat(&mut view, &cells, /*rows*/ 3);
        if action == "select" {
            view.extend_selection(/*column*/ 5, /*row*/ 1);
            assert_eq!(view.selected_text(&cells).as_deref(), Some("Alpha"));
        } else {
            assert_eq!(after, before);
        }
    }
}

#[test]
fn beginning_wait_keeps_live_content_through_new_output_prepend_and_resize() {
    let mut cells = vec![cell("previous answer")];
    let live = cell("live zero\nlive one\nlive two\nlive three");
    let mut view = TranscriptView {
        history: TranscriptHistoryState::Partial,
        ..TranscriptView::default()
    };
    view.sync_live_tail(
        /*width*/ 20,
        /*key*/ None,
        |width| Some(live.display_hyperlink_lines(width)),
    );
    let before = render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
    view.jump_to_beginning(&cells);
    cells.insert(/*index*/ 0, cell("older page"));
    view.history_loaded(&cells, 0..1);
    view.sync_live_tail(/*width*/ 20, /*key*/ None, |_| {
        Some(vec![HyperlinkLine::from("new streaming output")])
    });
    view.jump_to_beginning(&cells);
    assert_eq!(
        render(&mut view, &cells, /*width*/ 20, /*height*/ 2),
        before
    );
    let reading = view.position;
    render(&mut view, &cells, /*width*/ 12, /*height*/ 3);
    assert_eq!(
        (view.position, view.history),
        (reading, TranscriptHistoryState::LoadingBeginning)
    );
    assert_eq!(
        render(&mut view, &cells, /*width*/ 20, /*height*/ 2),
        before
    );
}

#[test]
fn transcript_interaction_cancels_pending_beginning_without_losing_received_history() {
    for key in [
        None,
        Some(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
        Some(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        Some(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
    ] {
        let mut cells = (0..20)
            .map(|index| cell(format!("line {index}")))
            .collect::<Vec<_>>();
        let mut view = TranscriptView {
            history: TranscriptHistoryState::Partial,
            ..TranscriptView::default()
        };
        render(&mut view, &cells, /*width*/ 24, /*height*/ 3);
        view.jump_to_beginning(&cells);
        match key {
            Some(key) if key.code == KeyCode::F(3) => view.begin_search(),
            Some(key) => {
                view.handle_key(key, &cells);
            }
            None => {
                view.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::ScrollUp,
                        column: 0,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    },
                    &cells,
                );
            }
        }
        assert_eq!(view.history, TranscriptHistoryState::LoadingOlder);
        let before = render(&mut view, &cells, /*width*/ 24, /*height*/ 3);
        cells.insert(/*index*/ 0, cell("received older history"));
        view.history_loaded(&cells, 0..1);
        view.history = TranscriptHistoryState::Complete;
        assert_eq!(
            render(&mut view, &cells, /*width*/ 24, /*height*/ 3),
            before
        );
    }
}

#[test]
fn returning_to_latest_cancels_beginning_intent_while_retaining_the_loaded_page() {
    for (beginning, latest) in [
        (
            KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
        ),
        (
            KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT),
        ),
        (
            KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ),
        (
            KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT | KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ),
    ] {
        let mut cells = vec![cell("newest answer\nlast line")];
        let mut view = TranscriptView {
            history: TranscriptHistoryState::Partial,
            ..TranscriptView::default()
        };
        render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
        view.handle_key(beginning, &cells);
        assert_eq!(view.history, TranscriptHistoryState::LoadingBeginning);
        view.handle_key(latest, &cells);
        assert_eq!(
            (view.history, view.position),
            (TranscriptHistoryState::LoadingOlder, Position::Latest),
        );
        cells.insert(
            /*index*/ 0,
            cell("older page first line\nsecond line\nthird line"),
        );
        view.history = TranscriptHistoryState::Partial;
        view.history_loaded(&cells, 0..1);
        assert!(!view.needs_history(&cells));
        insta::allow_duplicates! {
            insta::assert_snapshot!(text(&render(&mut view, &cells, /*width*/ 20, /*height*/ 2)), @"
            newest answer
            last line
            ");
        }
        view.handle_key(beginning, &cells);
        assert_eq!(view.history, TranscriptHistoryState::LoadingBeginning);
    }
}

#[test]
fn transcript_jumps_leave_typing_and_effort_shortcuts_to_the_composer() {
    let cells = vec![cell("current answer")];
    let mut view = TranscriptView::default();
    for key in [
        KeyEvent::new(KeyCode::Char('<'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('>'), KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT),
        KeyEvent::new(
            KeyCode::Char('<'),
            KeyModifiers::ALT | KeyModifiers::CONTROL,
        ),
        KeyEvent::new(KeyCode::Char('>'), KeyModifiers::ALT | KeyModifiers::SUPER),
        KeyEvent::new_with_kind(
            KeyCode::Char('<'),
            KeyModifiers::ALT,
            crossterm::event::KeyEventKind::Release,
        ),
    ] {
        assert!(view.handle_key(key, &cells).is_none(), "{key:?}");
        assert_eq!(view.position, Position::Latest);
    }
}

#[test]
fn scrolling_to_latest_cancels_beginning_and_keeps_selection_when_the_final_page_arrives() {
    for wheel in [false, true] {
        for select in [false, true] {
            let mut cells = vec![cell("older entry"), cell("latest answer")];
            let mut view = TranscriptView {
                history: TranscriptHistoryState::Partial,
                ..TranscriptView::default()
            };
            view.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL), &cells);
            render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
            if select {
                view.begin_selection(&cells, /*column*/ 0, /*row*/ 0, /*clicks*/ 3);
            }
            let selected = view.selected_text(&cells);
            if wheel {
                view.handle_mouse(
                    MouseEvent {
                        kind: MouseEventKind::ScrollDown,
                        column: 0,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    },
                    &cells,
                );
            } else {
                view.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), &cells);
            }
            assert_eq!(
                (view.history, view.position, view.selected_text(&cells)),
                (
                    TranscriptHistoryState::LoadingOlder,
                    Position::Latest,
                    selected.clone()
                ),
            );
            cells.insert(/*index*/ 0, cell("final older page"));
            cells[1] = cell("revised older entry");
            view.history = TranscriptHistoryState::Complete;
            view.history_loaded(&cells, 0..1);
            assert_eq!(
                (view.position, view.selected_text(&cells)),
                (Position::Latest, selected),
            );
            assert!(
                text(&render(
                    &mut view, &cells, /*width*/ 20, /*height*/ 2
                ))
                .contains("latest answer")
            );
        }
    }
}

#[test]
fn single_row_scrolling_crosses_an_entry_separator_in_both_directions() {
    let cells = vec![cell("first"), cell("second")];
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 20, /*height*/ 1);
    let mut frames = Vec::new();
    for rows in [-1, -1, 1, 1] {
        view.scroll(&cells, rows);
        frames.push(text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 1,
        )));
    }
    assert_eq!(frames, ["", "first", "", "second"]);
}

#[test]
fn selecting_within_an_edge_row_does_not_start_selection_autoscroll() {
    let cells = vec![cell(
        (0..40)
            .map(|row| format!("row {row:02}\n"))
            .collect::<String>(),
    )];
    for edge in [0, 5] {
        let mut view = TranscriptView::default();
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.scroll(&cells, /*rows*/ -12);
        let before = render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: edge,
                modifiers: KeyModifiers::NONE,
            },
            &cells,
        );
        for _ in 0..10 {
            assert!(!view.tick_selection(&cells));
            assert_eq!(
                render(&mut view, &cells, /*width*/ 20, /*height*/ 6),
                before
            );
        }
        view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 3,
                row: edge,
                modifiers: KeyModifiers::NONE,
            },
            &cells,
        );
        let selected = render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        assert_eq!(text(&selected), text(&before));
        assert_eq!(view.selected_text(&cells).as_deref(), Some("row"));
        for _ in 0..10 {
            assert!(!view.tick_selection(&cells));
            assert_eq!(
                render(&mut view, &cells, /*width*/ 20, /*height*/ 6),
                selected
            );
            assert_eq!(view.selected_text(&cells).as_deref(), Some("row"));
        }
        if edge == 0 {
            insta::assert_snapshot!("horizontal_selection_at_edge_0", text(&selected));
        }
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 3,
            row: edge,
            modifiers: KeyModifiers::NONE,
        };
        view.handle_mouse(
            MouseEvent {
                kind: if edge == 0 {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                },
                ..drag
            },
            &cells,
        );
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.handle_mouse(drag, &cells);
        assert!(!view.tick_selection(&cells));
        // A deliberate vertical drag can return to its starting edge and still autoscroll.
        for row in [2, edge] {
            view.handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: 3,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
                &cells,
            );
            render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        }
        assert!(view.tick_selection(&cells));
    }
}

#[test]
fn wheel_scrolling_pauses_selection_autoscroll_until_the_next_drag() {
    let cells = vec![cell(
        (0..40)
            .map(|row| format!("row {row:02}\n"))
            .collect::<String>(),
    )];
    let mut frames = Vec::new();
    for (kind, edge) in [
        (MouseEventKind::ScrollUp, 0),
        (MouseEventKind::ScrollDown, 5),
    ] {
        let mut view = TranscriptView::default();
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.scroll(&cells, /*rows*/ -12);
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.begin_selection(&cells, /*column*/ 0, /*row*/ 2, /*clicks*/ 1);
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 3,
            row: edge,
            modifiers: KeyModifiers::NONE,
        };
        // Wheel input before the first drag must not lose the original physical row.
        view.handle_mouse(MouseEvent { kind, ..drag }, &cells);
        assert!(!view.tick_selection(&cells));
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.handle_mouse(drag, &cells);
        assert!(view.tick_selection(&cells));
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        let selected = view.selected_text(&cells);
        view.handle_mouse(MouseEvent { kind, ..drag }, &cells);
        let after = render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        for _ in 0..10 {
            assert!(!view.tick_selection(&cells));
            assert_eq!(render(&mut view, &cells, /*width*/ 20, /*height*/ 6), after);
            assert_eq!(view.selected_text(&cells), selected);
        }
        frames.push(text(&after));
        view.handle_mouse(drag, &cells);
        assert!(view.tick_selection(&cells));
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        let selected = view.selected_text(&cells);
        view.handle_mouse(MouseEvent { kind, ..drag }, &cells);
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..drag
            },
            &cells,
        );
        assert!(!view.tick_selection(&cells));
        assert_eq!(view.selected_text(&cells), selected);
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: 2,
            ..drag
        };
        view.handle_mouse(click, &cells);
        view.handle_mouse(MouseEvent { kind, ..click }, &cells);
        render(&mut view, &cells, /*width*/ 20, /*height*/ 6);
        view.handle_mouse(click, &cells);
        assert_eq!(view.selected_text(&cells), None);
    }
    insta::assert_snapshot!("wheel_stops_selection_autoscroll", frames.join("\n\n"));
}

#[test]
fn only_visible_history_is_laid_out_and_repeated_frames_reuse_it() {
    let renders = Arc::new(AtomicUsize::new(/*v*/ 0));
    let mut cells = (0..10_000)
        .map(|index| {
            Arc::new(TestCell {
                text: format!("message {index}"),
                renders: Arc::clone(&renders),
            }) as Arc<dyn HistoryCell>
        })
        .collect::<Vec<_>>();
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 40, /*height*/ 20);
    let initial = renders.load(Ordering::Relaxed);
    assert!(
        initial <= 12,
        "laid out {initial} history entries for a 20-row viewport"
    );
    render(&mut view, &cells, /*width*/ 40, /*height*/ 20);
    assert_eq!(renders.load(Ordering::Relaxed), initial);
    for highlight in [Some(9_999), Some(9_998), Some(9_998), None] {
        view.set_highlight(highlight);
        render(&mut view, &cells, /*width*/ 40, /*height*/ 20);
        assert_eq!(renders.load(Ordering::Relaxed), initial);
    }

    // With older pages available, the app measures the preceding screenful after painting.
    view.history = TranscriptHistoryState::Partial;
    cells.extend((0..100).map(|_| {
        Arc::new(crate::history_cell::ReasoningSummaryCell::new(
            String::new(),
            "hidden detail".into(),
            std::path::Path::new("."),
            /*transcript_only*/ true,
        )) as Arc<dyn HistoryCell>
    }));
    render(&mut view, &cells, /*width*/ 40, /*height*/ 88);
    assert!(!view.needs_history(&cells));
    let warmed = renders.load(Ordering::Relaxed);
    render(&mut view, &cells, /*width*/ 40, /*height*/ 88);
    assert!(!view.needs_history(&cells));
    assert_eq!(renders.load(Ordering::Relaxed), warmed);
}

#[test]
fn selection_copies_source_across_wraps_and_survives_prepend() {
    let mut cells = vec![cell("alpha beta gamma delta")];
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 10, /*height*/ 5);
    view.begin_selection(&cells, /*column*/ 0, /*row*/ 0, /*clicks*/ 1);
    view.extend_selection(/*column*/ 5, /*row*/ 2);
    assert_eq!(
        view.selected_text(&cells),
        Some("alpha beta gamma delta".to_string())
    );
    cells.insert(/*index*/ 0, cell("earlier page"));
    render(&mut view, &cells, /*width*/ 20, /*height*/ 5);
    assert_eq!(
        view.selected_text(&cells),
        Some("alpha beta gamma delta".to_string())
    );
}

#[test]
fn resize_keeps_the_logical_reading_anchor() {
    let mut cells = vec![cell(
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda",
    )];
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 10, /*height*/ 2);
    view.scroll(&cells, /*rows*/ -2);
    let Position::Reading(anchor) = view.position else {
        panic!("reading anchor");
    };
    render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
    assert_eq!(view.position, Position::Reading(anchor));
    let replacement = cell("final answer");
    view.replace_range(&cells, 0..1, &replacement);
    cells.splice(0..1, [replacement]);
    assert_eq!(
        text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 2
        )),
        "final answer\n"
    );
    assert!(!view.is_following());
    assert!(!view.unseen_activity);
    cells.push(cell("new output"));
    assert!(parked_screen(&mut view, &cells, /*active*/ None).contains("new output"));
    render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
    assert!(view.unseen_activity);
}

#[test]
fn zero_sized_viewport_is_safe_and_empty_history_accepts_navigation() {
    let mut view = TranscriptView::default();
    render(&mut view, &[], /*width*/ 0, /*height*/ 0);
    view.scroll(&[], /*rows*/ -10);
    view.scroll(&[], /*rows*/ 10);
    assert_eq!(view.selected_text(&[]), None);
}

#[derive(Debug)]
struct MutableHistoryCell {
    version: Arc<AtomicUsize>,
    renders: Arc<AtomicUsize>,
}

impl HistoryCell for MutableHistoryCell {
    fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
        self.renders.fetch_add(/*val*/ 1, Ordering::Relaxed);
        let version = self.version.load(Ordering::Relaxed);
        (0..8)
            .map(|row| Line::from(format!("version {version} row {row}")))
            .collect()
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        self.display_lines(/*width*/ 80)
    }

    fn has_stable_transcript_height(&self) -> bool {
        false
    }
}

#[test]
fn cached_mutable_history_prevents_reusing_painted_geometry() {
    let mutable: Arc<dyn HistoryCell> = Arc::new(MutableHistoryCell {
        version: Arc::new(AtomicUsize::new(/*v*/ 1)),
        renders: Arc::default(),
    });
    let cells = vec![mutable, cell("static tail")];
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 24, /*height*/ 16);
    assert!(!view.can_scroll_without_refresh(&cells, /*live_key*/ None));
    drop(cells);

    let cells = vec![cell("static tail")];
    render(&mut view, &cells, /*width*/ 24, /*height*/ 16);
    assert!(view.can_scroll_without_refresh(&cells, /*live_key*/ None));
}

#[test]
fn mutable_history_formats_once_per_frame_and_refreshes_the_next_frame() {
    let version = Arc::new(AtomicUsize::new(/*v*/ 1));
    let renders = Arc::new(AtomicUsize::new(/*v*/ 0));
    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(MutableHistoryCell {
        version: Arc::clone(&version),
        renders: Arc::clone(&renders),
    })];
    let mut view = TranscriptView::default();
    let first = render(&mut view, &cells, /*width*/ 24, /*height*/ 5);
    assert_eq!(renders.load(Ordering::Relaxed), 1);
    version.store(/*val*/ 2, Ordering::Relaxed);
    let second = render(&mut view, &cells, /*width*/ 24, /*height*/ 5);
    assert_eq!(renders.load(Ordering::Relaxed), 2);
    assert!(text(&first).contains("version 1 row 3"));
    insta::assert_snapshot!(text(&second), @"
    version 2 row 3
    version 2 row 4
    version 2 row 5
    version 2 row 6
    version 2 row 7
    ");
    view.begin_search();
    view.paste_search("version 2");
    assert!(!view.advance_search(&cells));
    let matched = text(&render(
        &mut view, &cells, /*width*/ 24, /*height*/ 5,
    ));
    view.begin_selection(&cells, /*column*/ 0, /*row*/ 0, /*clicks*/ 3);
    version.store(/*val*/ 3, Ordering::Relaxed);
    view.end_selection(&cells);
    assert_eq!(
        text(&render(
            &mut view, &cells, /*width*/ 24, /*height*/ 5
        )),
        matched
    );
    view.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &cells,
    );
    assert!(!view.advance_search(&cells));
    assert!(
        text(&render(
            &mut view, &cells, /*width*/ 24, /*height*/ 5
        ))
        .contains("version 3")
    );
}

#[test]
fn selected_latest_content_keeps_new_activity_visible() {
    let mut cells = vec![cell("selected")];
    let mut view = TranscriptView::default();
    render(&mut view, &cells, /*width*/ 24, /*height*/ 3);
    view.begin_selection(&cells, /*column*/ 0, /*row*/ 0, /*clicks*/ 3);
    view.scroll(&cells, /*rows*/ 10);
    cells.push(cell("new output"));
    render(&mut view, &cells, /*width*/ 24, /*height*/ 3);
    assert!(!view.is_following());
    insta::assert_snapshot!(view.status_line_with_navigation("Enter/Ctrl+C copy · Esc clear selection", crate::motion::MotionMode::Reduced).to_string(), @"New activity · Enter/Ctrl+C copy · Esc clear selection");
}

#[test]
fn live_reader_survives_commit_new_tail_resize_and_selection_then_rejoins_latest() {
    let mut cells = vec![cell("before")];
    let original = cell("live zero\nlive one\nlive two\nlive three\nlive four\nlive five");
    let mut view = TranscriptView::default();
    view.sync_live_tail(/*width*/ 20, /*key*/ None, |width| {
        Some(original.display_hyperlink_lines(width))
    });
    render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
    view.scroll(&cells, /*rows*/ -2);
    let before = text(&render(
        &mut view, &cells, /*width*/ 20, /*height*/ 2,
    ));
    let reading = view.position;
    cells.push(Arc::clone(&original));
    view.sync_live_tail(/*width*/ 20, /*key*/ None, |_| None);
    assert_eq!(
        text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 2
        )),
        before
    );
    view.sync_live_tail(
        /*width*/ 20,
        /*key*/ None,
        |_| Some(vec![HyperlinkLine::from("new tail")]),
    );
    assert_eq!(
        text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 2
        )),
        before
    );
    render(&mut view, &cells, /*width*/ 9, /*height*/ 2);
    assert_eq!(view.position, reading);
    assert!(
        view.status_line_with_navigation("", crate::motion::MotionMode::Reduced)
            .to_string()
            .contains("New activity")
    );
    view.begin_selection(&cells, /*column*/ 0, /*row*/ 0, /*clicks*/ 3);
    assert_eq!(view.selected_text(&cells), Some("live two\n".to_string()));
    view.begin_search();
    assert!(!view.advance_search(&cells));
    view.handle_key(KeyCode::Esc.into(), &cells);
    assert_eq!(
        text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 2
        )),
        before
    );
    view.jump_to_latest();
    assert!(view.snapshot().is_none());
    insta::assert_snapshot!(text(&render(&mut view, &cells, /*width*/ 20, /*height*/ 2)), @"

    new tail
    ");
}

#[test]
fn scrolling_out_of_held_live_content_releases_its_revision() {
    let mut cells = vec![cell("before")];
    let original = cell("zero\none\ntwo\nthree\nfour\nfive");
    let mut view = TranscriptView::default();
    view.sync_live_tail(/*width*/ 20, /*key*/ None, |width| {
        Some(original.display_hyperlink_lines(width))
    });
    render(&mut view, &cells, /*width*/ 20, /*height*/ 2);
    view.scroll(&cells, /*rows*/ -2);
    assert!(view.held_reading.is_some());
    cells.push(Arc::clone(&original));
    view.sync_live_tail(/*width*/ 20, /*key*/ None, |_| None);
    view.scroll(&cells, /*rows*/ -100);
    assert!(view.held_reading.is_none());
    view.scroll(&cells, /*rows*/ 100);
    assert!(view.is_following());
    assert!(
        text(&render(
            &mut view, &cells, /*width*/ 20, /*height*/ 2
        ))
        .contains("five")
    );
}

#[test]
fn repeated_resize_preserves_plain_and_markdown_passages_before_the_next_draw() {
    let passage = (0..40)
        .map(|index| format!("café{index:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    let entries = [
        cell(passage.clone()),
        Arc::new(crate::history_cell::AgentMarkdownCell::new(
            passage,
            std::path::Path::new("/workspace"),
        )) as Arc<dyn HistoryCell>,
    ];
    for entry in entries {
        let cells = vec![cell("older entry"), entry];
        let mut view = TranscriptView::default();
        render(&mut view, &cells, /*width*/ 18, /*height*/ 3);
        view.scroll(&cells, /*rows*/ -5);
        // Resize can arrive before the first frame at this new reading position.
        let before_resize = view.position;
        let wide = text(&render(
            &mut view, &cells, /*width*/ 34, /*height*/ 3,
        ));
        let original = render(&mut view, &cells, /*width*/ 18, /*height*/ 3);
        assert_eq!(view.position, before_resize);
        let original_text = text(&original);
        let first_word = original_text
            .split_whitespace()
            .find(|word| word.starts_with("café"))
            .expect("visible Unicode passage");
        assert!(wide.contains(first_word));
        let narrow = render(&mut view, &cells, /*width*/ 12, /*height*/ 3);
        assert!(text(&narrow).contains(first_word));
        assert_eq!(
            render(&mut view, &cells, /*width*/ 18, /*height*/ 3),
            original
        );
        assert!(!view.is_following());
    }
}

#[test]
fn resizing_repeated_lines_keeps_the_same_occurrence() {
    let duplicate = "alpha beta gamma delta";
    let mut cells = vec![cell(format!(
        "{duplicate}\n{duplicate}\nsecond occurrence ends\ntrailing one\ntrailing two\ntrailing three"
    ))];
    let mut view = TranscriptView::default();
    view.jump_to_entry(&cells, /*index*/ 0);
    render(&mut view, &cells, /*width*/ 12, /*height*/ 2);
    view.scroll(&cells, /*rows*/ 3);
    let original = cells[0]
        .raw_lines()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    cells.insert(/*index*/ 0, cell("older report"));
    view.history_loaded(&cells, 0..1);
    let replacement = cell(format!("older report\n\n{original}"));
    view.replace_group(&cells, 0..2, &replacement);
    cells.splice(0..2, [replacement]);
    let wide = render(&mut view, &cells, /*width*/ 24, /*height*/ 2);
    insta::assert_snapshot!(text(&wide), @"
    alpha beta gamma delta
    second occurrence ends
    ");
    let narrow = render(&mut view, &cells, /*width*/ 12, /*height*/ 2);
    insta::assert_snapshot!(text(&narrow), @"
    gamma delta
    second
    ");
}

#[test]
fn resize_uses_the_passage_from_the_current_live_or_replaced_entry() {
    for entry_kind in ["live", "replaced"] {
        let initial = (0..40)
            .map(|index| format!("old{index:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let revised = (0..40)
            .map(|index| format!("café{index:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut view = TranscriptView::default();
        let mut cells = Vec::new();
        if entry_kind == "live" {
            view.sync_live_tail(/*width*/ 18, /*key*/ None, |_| {
                Some(crate::terminal_hyperlinks::plain_hyperlink_lines(vec![
                    initial.into(),
                ]))
            });
        } else {
            cells.push(cell(initial));
        }
        render(&mut view, &cells, /*width*/ 18, /*height*/ 3);
        view.scroll(&cells, /*rows*/ -5);
        if entry_kind == "live" {
            view.sync_live_tail(/*width*/ 18, /*key*/ None, |_| {
                Some(crate::terminal_hyperlinks::plain_hyperlink_lines(vec![
                    revised.clone().into(),
                ]))
            });
        } else {
            cells[0] = cell(revised.clone());
        }
        let current = render(&mut view, &cells, /*width*/ 18, /*height*/ 3);
        let current_text = text(&current);
        let first_word = current_text.split_whitespace().next().unwrap();
        if entry_kind == "live" {
            view.sync_live_tail(/*width*/ 34, /*key*/ None, |_| {
                Some(crate::terminal_hyperlinks::plain_hyperlink_lines(vec![
                    revised.clone().into(),
                ]))
            });
        }
        let wide = render(&mut view, &cells, /*width*/ 34, /*height*/ 3);
        assert!(text(&wide).contains(first_word), "{entry_kind}");
        if entry_kind == "live" {
            view.sync_live_tail(/*width*/ 18, /*key*/ None, |_| {
                Some(crate::terminal_hyperlinks::plain_hyperlink_lines(vec![
                    revised.into(),
                ]))
            });
        }
        assert_eq!(
            render(&mut view, &cells, /*width*/ 18, /*height*/ 3),
            current,
            "{entry_kind}"
        );
    }
}

#[test]
fn history_prefetch_counts_rows_in_preceding_entries() {
    for preceding_rows in [1, 100] {
        let cells = vec![
            cell(
                (0..preceding_rows)
                    .map(|row| format!("older {row}\n"))
                    .collect::<String>(),
            ),
            cell("current first\ncurrent last"),
        ];
        let mut view = TranscriptView::default();
        render(&mut view, &cells, /*width*/ 24, /*height*/ 4);
        assert_eq!(view.near_start(&cells), preceding_rows == 1);
        view.jump_to_entry(&cells, /*index*/ 1);
        assert_eq!(view.near_start(&cells), preceding_rows == 1);
        view.jump_to_entry(&cells, /*index*/ 0);
        assert!(view.near_start(&cells));
    }
}

#[test]
fn user_prompt_has_a_background_without_a_terminal_palette() {
    use crate::history_cell::new_user_prompt;
    use codex_protocol::user_input::TextElement;
    use std::path::PathBuf;

    let message = "First steering message";
    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(new_user_prompt(
        message.into(),
        vec![TextElement::new((0..5).into(), Some("First".into()))],
        vec![PathBuf::from("screenshot.png")],
        Vec::new(),
    ))];
    crate::terminal_palette::with_test_default_colors(
        /*colors*/ None::<crate::terminal_probe::DefaultColors>,
        || {
            let mut view = TranscriptView::default();
            let buffer = render(&mut view, &cells, /*width*/ 32, /*height*/ 8);
            insta::assert_snapshot!(
                "user_prompt_has_a_background_without_a_terminal_palette",
                format!("{buffer:?}")
            );
        },
    );
}

#[test]
fn spoken_prompt_selection_keeps_its_surface_contrast() {
    use crate::history_cell::new_spoken_user_prompt;
    use crate::terminal_palette::rgb_color;
    use ratatui::style::Color;
    use ratatui::style::Modifier;

    for (colors, foreground, background) in [
        (None, (238, 238, 238), (68, 68, 68)),
        (
            Some(crate::terminal_probe::DefaultColors {
                fg: (30, 30, 30),
                bg: (255, 255, 255),
            }),
            (30, 30, 30),
            (249, 249, 249),
        ),
        (
            Some(crate::terminal_probe::DefaultColors {
                fg: (238, 238, 238),
                bg: (16, 16, 16),
            }),
            (238, 238, 238),
            (54, 54, 54),
        ),
    ] {
        crate::terminal_palette::with_test_default_colors(colors, || {
            let cells: Vec<Arc<dyn HistoryCell>> =
                vec![Arc::new(new_spoken_user_prompt("one\nnext".into()))];
            for detailed in [false, true] {
                let mut view = TranscriptView {
                    detailed,
                    ..TranscriptView::default()
                };
                let before = render(&mut view, &cells, /*width*/ 20, /*height*/ 5);
                let rendered = text(&before);
                let first = rendered
                    .lines()
                    .position(|row| row.contains("› one"))
                    .unwrap() as u16;
                let second = rendered
                    .lines()
                    .position(|row| row.contains("next"))
                    .unwrap() as u16;
                view.begin_selection(&cells, /*column*/ 2, first, /*clicks*/ 1);
                view.extend_selection(/*column*/ 2, second);
                let selected = render(&mut view, &cells, /*width*/ 20, /*height*/ 5);
                let newline = &selected[(5, first)];
                assert_eq!(
                    (
                        view.selected_text(&cells).as_deref(),
                        selected[(0, first)].fg,
                        newline.fg,
                        newline.bg,
                        newline.modifier.contains(Modifier::REVERSED),
                    ),
                    (
                        Some("one\n"),
                        Color::Red,
                        rgb_color(foreground),
                        rgb_color(background),
                        true
                    )
                );
            }
        });
    }
}

fn parked_screen(
    view: &mut TranscriptView,
    cells: &[Arc<dyn HistoryCell>],
    active: Option<&dyn HistoryCell>,
) -> String {
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 40, /*height*/ 8,
    );
    let mut buf = Buffer::empty(area);
    let summary = view.sync_live_tool_summary(cells, /*enabled*/ true, active);
    view.sync_tool_tail(
        area.width,
        /*key*/ None,
        summary,
        active,
        |_| Vec::new(),
    );
    view.render_passive(area, &mut buf, cells, /*inset*/ 0);
    text(&buf).trim_end().to_owned()
}

fn turn_screen(view: &mut TranscriptView, cells: &[Arc<dyn HistoryCell>]) -> String {
    text(&render(view, cells, /*width*/ 52, /*height*/ 22))
}

#[test]
fn tool_disclosure_hides_output() {
    let image = crate::test_support::image_generation_cell(
        "image".into(),
        "failed",
        Some("private prompt".into()),
        /*saved_path*/ None,
    );
    let cells: &[Arc<dyn HistoryCell>] = &[Arc::new(image)];
    let mut view = TranscriptView::default();
    let collapsed = parked_screen(&mut view, cells, /*active*/ None);
    view.handle_key(KeyCode::F(4).into(), cells);
    view.handle_key(KeyCode::Enter.into(), cells);
    let expanded = parked_screen(&mut view, cells, /*active*/ None);
    insta::assert_snapshot!(format!("{collapsed}\n{expanded}"), @r"
        ▸ Image generation failed
        ▾ Image generation failed
          Image generation failed
    ");
}

fn assistant_message(
    text: &str,
    phase: Option<codex_protocol::models::MessagePhase>,
) -> Arc<dyn HistoryCell> {
    Arc::new(
        crate::history_cell::AgentMarkdownCell::new(
            text.into(),
            &crate::test_support::test_path_buf("/repo"),
        )
        .with_phase(phase),
    )
}

#[test]
fn collapsing_tool_group_refills_viewport() {
    let mut cells = vec![
        prompt("Check the field notes"),
        cell("Opened the field notes\nChecking dates and locations\nChecking names and totals"),
    ];
    for id in 1..=6 {
        cells.push(Arc::new(crate::history_cell::new_web_search_call(
            format!("lookup-{id}"),
            format!("field note {id}"),
            codex_app_server_protocol::WebSearchAction::Other,
        )));
    }
    cells.push(cell("Checking the last source"));
    let mut view = TranscriptView::default();
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    let screen = |view: &mut TranscriptView| {
        text(&render(view, &cells, /*width*/ 52, /*height*/ 8))
    };
    let initial = screen(&mut view);
    view.handle_key(KeyCode::F(4).into(), &cells);
    view.handle_key(KeyCode::Enter.into(), &cells);
    screen(&mut view);
    // Read down to the expanded group's details, then close it in place.
    view.scroll(&cells, /*rows*/ 2);
    let expanded = screen(&mut view);
    assert!(expanded.contains("▾ 6 tool calls"), "{expanded}");
    view.handle_key(KeyCode::Enter.into(), &cells);
    let collapsed = screen(&mut view);
    assert_eq!(collapsed, initial);
    assert!(view.is_activity_focused());
    assert!(!view.is_following());
    assert_eq!(screen(&mut view), collapsed);
    insta::assert_snapshot!(collapsed);
}

#[test]
fn hidden_reasoning_keeps_the_next_command_in_the_same_tool_group() {
    let [mut first, mut next] = ["lint", "test"].map(|id| {
        crate::exec_cell::new_active_exec_command(
            id.into(),
            vec!["just".into(), id.into()],
            Vec::new(),
            codex_app_server_protocol::CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        )
    });
    first.complete_call(
        "lint",
        crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, "lint passed".into()),
        std::time::Duration::ZERO,
    );
    let reasoning = crate::history_cell::new_reasoning_summary_block(
        vec!["**Checking tests**".into()],
        std::path::Path::new("."),
    );
    let cells: &[Arc<dyn HistoryCell>] = &[Arc::new(first), Arc::new(*reasoning)];
    next.append_output("test", "running tests\n");
    let mut view = TranscriptView::default();
    let screen = parked_screen(&mut view, cells, Some(&next));
    insta::assert_snapshot!(screen, @"    ▸ 2 tool calls · Running just test");
    assert!(view.toggle_disclosure_at(cells, /*column*/ 4, /*row*/ 0));
    let list = parked_screen(&mut view, cells, Some(&next));
    view.handle_key(KeyCode::Down.into(), cells);
    view.handle_key(KeyCode::Enter.into(), cells);
    let first = parked_screen(&mut view, cells, Some(&next));
    insta::assert_snapshot!(format!("{list}\n{first}"), @r"
        ▾ 2 tool calls · Running just test
          ▸ Ran just lint
          ▸ Running just test
        ▾ 2 tool calls · Running just test
          ▾ Ran just lint
    $ just lint
    lint passed
    ✓ • 0ms
          ▸ Running just test
    ");
    assert!(view.toggle_disclosure_at(cells, /*column*/ 6, /*row*/ 5));
    let both = parked_screen(&mut view, cells, Some(&next));
    assert!(
        both.contains("lint passed") && both.contains("running tests"),
        "{both}"
    );
    view.unseen_activity = false;
    next.append_output("test", "more output\n");
    parked_screen(&mut view, cells, Some(&next));
    assert!(view.unseen_activity);
    view.handle_key(KeyCode::Down.into(), cells);
    view.handle_key(KeyCode::Left.into(), cells);
    assert_eq!(parked_screen(&mut view, cells, Some(&next)), first);
    view.handle_key(KeyCode::Up.into(), cells);
    view.handle_key(KeyCode::Left.into(), cells);
    assert_eq!(parked_screen(&mut view, cells, Some(&next)), list);
    let mut reader = view;
    assert!(reader.toggle_disclosure_at(cells, /*column*/ 6, /*row*/ 2));
    parked_screen(&mut reader, cells, Some(&next));
    reader.unseen_activity = false;

    let mut view = TranscriptView::default();
    let live = Some(cells[0].as_ref());
    parked_screen(&mut view, &[], live);
    assert!(view.toggle_disclosure_at(&[], /*column*/ 4, /*row*/ 0));
    assert!(parked_screen(&mut view, &[], live).contains("lint passed"));
    assert_eq!(parked_screen(&mut view, cells, Some(&next)), first);
    view.handle_key(KeyCode::Enter.into(), cells);
    assert_eq!(parked_screen(&mut view, cells, Some(&next)), list);
    let narrow = |view: &mut TranscriptView| {
        text(&render(view, cells, /*width*/ 40, /*height*/ 1))
    };
    narrow(&mut view);
    view.scroll(cells, /*rows*/ 1);
    assert_eq!(narrow(&mut view).trim(), "▸ Ran just lint");
    view.handle_key(KeyCode::Enter.into(), cells);
    assert_eq!(narrow(&mut view).trim(), "▾ Ran just lint");
    view.jump_to_latest();
    parked_screen(&mut view, cells, Some(&next));

    view.begin_selection(cells, /*column*/ 1, /*row*/ 3, /*clicks*/ 2);
    next.complete_call(
        "test",
        crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, "tests passed".into()),
        std::time::Duration::ZERO,
    );
    let mut committed = cells.to_vec();
    committed.push(Arc::new(next));
    reader.sync_live_tool_summary(&committed, /*enabled*/ true, /*active*/ None);
    reader.sync_history_tail(&committed);
    assert!(reader.unseen_activity);
    reader.handle_key(KeyCode::Enter.into(), &committed);
    assert!(!parked_screen(&mut reader, &committed, /*active*/ None).contains("tests passed"));
    parked_screen(&mut view, &committed, /*active*/ None);
    assert!(view.toggle_disclosure_at(&committed, /*column*/ 6, /*row*/ 5));
    let completed = parked_screen(&mut view, &committed, /*active*/ None);
    assert!(completed.contains("tests passed"), "{completed}");
    // An older page can prepend another command to the focused one.
    let mut paged = TranscriptView::default();
    let newer = &committed[2..];
    parked_screen(&mut paged, newer, /*active*/ None);
    assert!(paged.toggle_disclosure_at(newer, /*column*/ 4, /*row*/ 0));
    parked_screen(&mut paged, &committed, /*active*/ None);
    paged.scroll(&committed, /*rows*/ -8);
    let before = turn_screen(&mut paged, &committed);
    assert!(
        before.contains("tests passed") && before.contains("▾ Ran 2 commands"),
        "{before}"
    );
    paged.handle_key(KeyCode::Enter.into(), &committed);
    assert!(turn_screen(&mut paged, &committed).contains("▸ Ran just test"));

    // Copy across both open commands, including the header shared with the first one.
    let mut copy = committed.clone();
    copy.insert(/*index*/ 0, cell("Checking"));
    view.sync_turn_details(&copy, /*enabled*/ true, /*active*/ None);
    view.jump_to_latest();
    let screen = turn_screen(&mut view, &copy);
    let end = screen
        .lines()
        .position(|line| line.contains("tests passed"))
        .unwrap() as u16;
    view.begin_selection(&copy, /*column*/ 0, /*row*/ 0, /*clicks*/ 1);
    view.extend_selection(/*column*/ 12, end);
    render(&mut view, &copy, /*width*/ 32, /*height*/ 20);
    assert_eq!(
        view.selected_text(&copy).as_deref(),
        Some("Checking\njust lint\nlint passed\n✓ • 0ms\njust test\ntests passed")
    );
    view.end_selection(&copy);
    parked_screen(&mut view, &committed, /*active*/ None);
    for output in ["tests passed", "lint passed", "just lint"] {
        view.cancel_search();
        if output == "just lint" {
            view = TranscriptView::default();
            parked_screen(&mut view, &committed, /*active*/ None);
        }
        view.begin_search();
        view.paste_search(output);
        while view.advance_search(&committed) {}
        view.handle_key(KeyCode::Enter.into(), &committed);
        let found = turn_screen(&mut view, &committed);
        assert_eq!(found.matches(output).count(), 1, "{found}");
        let row = found
            .lines()
            .position(|line| line.contains("Hide details"))
            .unwrap_or_else(|| panic!("{output}: {found}")) as u16;
        assert!(view.toggle_disclosure_at(&committed, /*column*/ 4, row));
        assert!(!turn_screen(&mut view, &committed).contains(output));
    }
    view.handle_key(KeyCode::Right.into(), &committed);
    assert!(turn_screen(&mut view, &committed).contains("▾ Ran 2 commands"));
}

#[test]
fn hiding_a_read_match_preserves_an_open_command() {
    let cells = [("cat notes", "needle"), ("just test", "tests passed")].map(|(id, output)| {
        let args = id.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let mut command = crate::exec_cell::new_active_exec_command(
            id.into(),
            args.clone(),
            codex_shell_command::parse_command::parse_command(&args),
            codex_app_server_protocol::CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        );
        command.complete_call(
            id,
            crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, output.into()),
            std::time::Duration::ZERO,
        );
        Arc::new(command) as Arc<dyn HistoryCell>
    });
    let mut view = TranscriptView::default();
    parked_screen(&mut view, &cells, /*active*/ None);
    for key in [KeyCode::F(4), KeyCode::Enter, KeyCode::Down, KeyCode::Enter] {
        view.handle_key(key.into(), &cells);
        turn_screen(&mut view, &cells);
    }
    let opened = turn_screen(&mut view, &cells);
    assert!(opened.contains("tests passed"), "{opened}");
    view.begin_search();
    view.paste_search("needle");
    while view.advance_search(&cells) {}
    view.handle_key(KeyCode::Enter.into(), &cells);
    let found = turn_screen(&mut view, &cells);
    let row = found
        .lines()
        .position(|line| line.contains("Hide details"))
        .unwrap() as u16;
    assert!(view.toggle_disclosure_at(&cells, /*column*/ 4, row));
    assert_eq!(turn_screen(&mut view, &cells), opened);
}

#[test]
fn late_command_completion_keeps_tool_groups_independent() {
    use codex_app_server_protocol::CommandExecutionSource;
    use codex_protocol::models::MessagePhase::Commentary;

    let command = || {
        crate::exec_cell::new_active_exec_command(
            "background".into(),
            vec!["check".into()],
            Vec::new(),
            CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        )
    };
    let mut view = TranscriptView::default();
    let running = command();
    let mut cells: Vec<Arc<dyn HistoryCell>> = Vec::new();
    parked_screen(&mut view, &cells, Some(&running));
    assert!(view.toggle_disclosure_at(&cells, /*column*/ 4, /*row*/ 0));

    // The running cell is already in history when the result arrives after commentary.
    cells.push(Arc::new(running));
    cells.push(assistant_message("Checking the result.", Some(Commentary)));
    let mut completed = command();
    completed.complete_call(
        "background",
        crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, "all checks passed".into()),
        std::time::Duration::ZERO,
    );
    view.jump_to_latest();
    let live_result = parked_screen(&mut view, &cells, Some(&completed));
    cells.push(Arc::new(completed));
    let independent = parked_screen(&mut view, &cells, /*active*/ None);
    assert!(
        live_result.contains("▾ Running check") && live_result.contains("▸ Ran check"),
        "{live_result}"
    );
    insta::assert_snapshot!(independent, @r"
        ▾ Running check
    $ check

    • Checking the result.
        ▸ Ran check
    ");

    let row = independent
        .lines()
        .position(|line| line.contains("Ran check"))
        .unwrap() as u16;
    assert!(view.toggle_disclosure_at(&cells, /*column*/ 4, row));
    let both = parked_screen(&mut view, &cells, /*active*/ None);
    assert!(
        both.contains("▾ Running check")
            && both.contains("▾ Ran check\n$ check\nall checks passed"),
        "{both}"
    );
    view.handle_key(KeyCode::Enter.into(), &cells);
    assert_eq!(
        parked_screen(&mut view, &cells, /*active*/ None),
        independent
    );
    assert!(view.toggle_disclosure_at(&cells, /*column*/ 4, /*row*/ 0));
    let closed = parked_screen(&mut view, &cells, /*active*/ None);
    assert!(
        closed.contains("▸ Running check") && closed.contains("▸ Ran check"),
        "{closed}"
    );
}

#[test]
fn late_tool_result_stays_independent_across_turns() {
    let tool = || {
        crate::history_cell::new_active_mcp_tool_call(
            "lookup".into(),
            crate::history_cell::McpInvocation {
                environment_id: None,
                server: "docs".into(),
                tool: "search".into(),
                arguments: None,
            },
            /*animations_enabled*/ false,
        )
    };
    let mut cells = vec![prompt("Start a lookup"), Arc::new(tool())];
    let mut view = TranscriptView::default();
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    turn_screen(&mut view, &cells);
    view.handle_key(KeyCode::F(4).into(), &cells);
    view.handle_key(KeyCode::Enter.into(), &cells);

    cells.push(prompt("Continue"));
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    let mut result = tool();
    result.complete(std::time::Duration::ZERO, Err("Offline".into()));
    cells.push(Arc::new(result));
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    view.jump_to_latest();
    let screen = turn_screen(&mut view, &cells);
    assert!(
        screen.contains("▾ Calling") && screen.contains("▸ Failed"),
        "{screen}"
    );
}

#[test]
fn tool_groups_expand_independently_inside_a_completed_turn() {
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::new_active_exec_command;
    use codex_app_server_protocol::CommandExecutionSource;
    use codex_protocol::models::MessagePhase::Commentary;
    use codex_protocol::models::MessagePhase::FinalAnswer;
    let mut cells = vec![
        prompt("Check why the service writes a diagnostic to stderr each time it starts."),
        assistant_message("Checking stderr.", Some(Commentary)),
    ];
    for id in ["hello", "world"] {
        let mut command = new_active_exec_command(
            id.into(),
            vec!["echo".into(), id.into()],
            Vec::new(),
            CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        );
        command.complete_call(
            id,
            CommandOutput::new(/*exit_code*/ 0, "output sentinel".into()),
            std::time::Duration::ZERO,
        );
        cells.push(Arc::new(command));
    }
    cells.push(assistant_message(
        "The path is valid.",
        Some(codex_protocol::models::MessagePhase::PartialAnswer),
    ));
    cells.push(assistant_message(
        "The fixture is missing.",
        Some(FinalAnswer),
    ));
    let mut view = TranscriptView::default();
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    assert!(turn_screen(&mut view, &cells).contains("Checking stderr."));
    cells.push(Arc::new(crate::history_cell::FinalMessageSeparator::new(
        /*elapsed_seconds*/ None, /*runtime_metrics*/ None,
    )));
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    insta::assert_snapshot!(turn_screen(&mut view, &cells).trim(), @r"
    › Check why the service writes a diagnostic to
      stderr each time it starts.


    ▸ 3 previous messages

    • The path is valid.

    • The fixture is missing.
    ");

    // The initial page may include the completed work but omit the prompt
    // that owns its disclosure. Keep the answers visible while paging.
    let split = &cells[1..];
    let mut paged = TranscriptView {
        history: TranscriptHistoryState::Partial,
        ..Default::default()
    };
    paged.sync_turn_details(split, /*enabled*/ true, /*active*/ None);
    assert!(turn_screen(&mut paged, split).contains("Checking stderr."));
    paged.preloaded_cloud = true;
    insta::assert_snapshot!(turn_screen(&mut paged, split).trim(), @r"
    • The path is valid.

    • The fixture is missing.
    ");
    assert!(paged.begin_select_mode(split));
    assert!(!paged.needs_history(split));
    paged.handle_select_mode_key(KeyCode::PageUp.into(), split);
    assert!(paged.needs_history(split));
    paged.jump_to_latest();
    paged.history = TranscriptHistoryState::LoadingOlder;
    assert!(!turn_screen(&mut paged, split).contains("Checking stderr."));
    paged.set_presentation(/*detailed*/ true, HistoryRenderMode::Rich);
    assert!(turn_screen(&mut paged, split).contains("Checking stderr."));
    paged.set_presentation(/*detailed*/ false, HistoryRenderMode::Rich);
    for state in [
        TranscriptHistoryState::Failed,
        TranscriptHistoryState::Complete,
    ] {
        paged.history = state;
        assert!(turn_screen(&mut paged, split).contains("Checking stderr."));
    }

    // The wrapped prompt is taller than this viewport. Keyboard expansion keeps its control visible.
    let narrow = |view: &mut TranscriptView| {
        text(&render(view, &cells, /*width*/ 25, /*height*/ 3))
    };
    narrow(&mut view);
    view.handle_key(KeyCode::F(4).into(), &cells);
    narrow(&mut view);
    view.handle_key(KeyCode::Enter.into(), &cells);
    assert!(narrow(&mut view).contains("▾ 3 previous messages"));
    let expanded = turn_screen(&mut view, &cells);
    assert!(expanded.contains("Checking stderr.") && expanded.contains("▸ Ran 2 commands"));
    assert!(!expanded.contains("Ran echo hello"));
    view.handle_key(KeyCode::Down.into(), &cells);
    view.handle_key(KeyCode::Enter.into(), &cells);
    let expanded = turn_screen(&mut view, &cells);
    assert!(expanded.contains("▾ Ran 2 commands"));
    assert!(expanded.contains("Ran echo hello") && expanded.contains("Ran echo world"));
    assert!(!expanded.contains("output sentinel"));
    view.begin_search();
    view.paste_search("fixture is missing");
    while view.advance_search(&cells) {}
    view.handle_key(KeyCode::Enter.into(), &cells);
    let matched = view.search.match_anchor().expect("final answer match");
    view.scroll(&cells, /*rows*/ -20);
    let frame = turn_screen(&mut view, &cells);
    let row = |needle: &str| {
        frame
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in {frame}")) as u16
    };
    view.begin_selection(
        &cells,
        /*column*/ 5,
        row("Checking stderr."),
        /*clicks*/ 2,
    );
    assert!(view.toggle_disclosure_at(&cells, /*column*/ 0, row("previous messages")));
    let collapsed = turn_screen(&mut view, &cells);
    assert!(!collapsed.contains("Checking stderr.") && !collapsed.contains("Ran 2 commands"));
    assert!(collapsed.contains("The fixture is missing."));
    assert_eq!(view.search.match_anchor(), Some(matched));
    view.handle_key(KeyCode::Esc.into(), &cells);
    view.set_presentation(/*detailed*/ true, HistoryRenderMode::Rich);
    assert!(turn_screen(&mut view, &cells).contains("output sentinel"));
    view.set_presentation(/*detailed*/ false, HistoryRenderMode::Rich);

    view.sync_turn_details(&cells, /*enabled*/ false, /*active*/ None);
    view.jump_to_latest();
    let disabled = turn_screen(&mut view, &cells);
    assert!(disabled.contains("Checking stderr."));
    assert!(disabled.contains("output sentinel"));
}

#[test]
fn legacy_progress_stays_visible_until_a_final_answer() {
    use codex_protocol::models::MessagePhase::FinalAnswer;
    let completed = |id: &str, query: &str| {
        Arc::new(crate::history_cell::new_web_search_call(
            id.into(),
            query.into(),
            codex_app_server_protocol::WebSearchAction::Other,
        ))
    };
    let mut cells = vec![
        prompt("Check the fixture"),
        assistant_message("Intermediate progress", /*phase*/ None),
    ];
    let search = crate::history_cell::new_active_web_search_call(
        "search".into(),
        String::new(),
        /*animations_enabled*/ false,
    );
    let mut view = TranscriptView::default();
    parked_screen(&mut view, &cells, Some(&search));
    view.handle_key(KeyCode::F(4).into(), &cells);
    assert!(view.is_activity_focused());
    view.jump_to_entry(&cells, cells.len());
    cells.push(Arc::new(search));
    cells.push(completed("search", "fixture"));
    parked_screen(&mut view, &cells, /*active*/ None);
    assert!(!view.is_activity_focused());
    assert!(
        matches!(view.position, Position::Reading(anchor) if anchor.key == EntryKey::cell(cells.last().unwrap()))
    );
    view.jump_to_latest();
    let active = turn_screen(&mut view, &cells);
    insta::assert_snapshot!(active.trim(), @r"
    › Check the fixture


    • Intermediate progress

    • Searched the web for fixture
    ");
    cells.push(completed("search-2", "docs"));
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    assert!(turn_screen(&mut view, &cells).contains("⌕ 2 tool calls · Searched the web for docs"));
    view.handle_key(KeyCode::F(4).into(), &cells);
    view.handle_key(KeyCode::Enter.into(), &cells);
    assert!(
        turn_screen(&mut view, &cells)
            .contains("      Searched the web for fixture\n      Searched the web for docs")
    );
    let last_row = view.area.y + view.visible.len() as u16 - 1;
    view.begin_selection(&cells, /*column*/ 15, last_row, /*clicks*/ 2);
    let older = crate::test_support::image_generation_cell(
        "older".into(),
        "failed",
        /*revised_prompt*/ None,
        /*saved_path*/ None,
    );
    cells.insert(/*index*/ 2, Arc::new(older));
    view.history_loaded(&cells, 2..3);
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    view.scroll(&cells, /*rows*/ -20);
    let held = turn_screen(&mut view, &cells);
    assert!(held.contains("▸ Image generation failed"), "{held}");
    assert_eq!(
        held.matches("      Searched the web for fixture").count(),
        1,
        "{held}"
    );
    view.end_selection(&cells);
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    let joined = turn_screen(&mut view, &cells);
    assert!(joined.contains("▾ 3 tool calls"));
    assert!(joined.contains("      Image generation failed\n      Searched the web for fixture\n      Searched the web for docs"));
    cells.extend([
        assistant_message("Fixture verified", /*phase*/ None),
        Arc::new(crate::history_cell::FinalMessageSeparator::new(
            /*elapsed_seconds*/ None, /*runtime_metrics*/ None,
        )),
        Arc::new(crate::history_cell::FinalMessageSeparator::new(
            Some(2),
            /*runtime_metrics*/ None,
        )),
        cell("Code review started"),
        assistant_message("Review complete", Some(FinalAnswer)),
    ]);
    view.sync_turn_details(&cells, /*enabled*/ true, /*active*/ None);
    let screen = turn_screen(&mut view, &cells);
    assert!(screen.contains("▸ Worked for 2s"), "{screen}");
    assert!(screen.contains("Fixture verified") && screen.contains("Review complete"));
    assert!(!screen.contains("Intermediate progress"));
}

#[test]
fn live_search_group_keeps_its_summary_in_the_parked_pane() {
    use codex_app_server_protocol::CommandExecutionSource;
    use codex_shell_command::parse_command::parse_command;
    let search = |query: &str| ["rg", "-l", query, "src"].map(str::to_owned).to_vec();
    let first_call = search("TODO");
    let second_call = search("FIXME");
    let mut command = crate::exec_cell::new_active_exec_command(
        "first".into(),
        first_call.clone(),
        parse_command(&first_call),
        CommandExecutionSource::Agent,
        /*interaction_input*/ None,
        /*animations_enabled*/ false,
    );
    command.append_output("first", "private output");
    let mut view = TranscriptView::default();
    let first = parked_screen(&mut view, &[], Some(&command));
    let mut focused = TranscriptView::default();
    parked_screen(&mut focused, &[], Some(&command));
    focused.handle_key(KeyCode::F(4).into(), &[]);
    focused.handle_key(KeyCode::Enter.into(), &[]);
    view.scroll(&[], /*rows*/ 0); // Pin the visible live row.
    assert!(command.add_call(
        "second".into(),
        second_call.clone(),
        parse_command(&second_call),
        CommandExecutionSource::Agent,
        /*interaction_input*/ None
    ));
    let mut declined = command.clone();
    let summary = view.sync_live_tool_summary(&[], /*enabled*/ true, Some(&command));
    view.sync_tool_tail(
        /*width*/ 40,
        /*key*/ None,
        summary,
        Some(&command),
        |_| Vec::new(),
    );
    assert!(view.unseen_activity);
    assert!(!view.current_tail_is_visible(&[]));
    view.jump_to_latest();
    let grouped = parked_screen(&mut view, &[], Some(&command));
    assert!(
        parked_screen(&mut focused, &[], Some(&command)).contains("Searching for FIXME in src")
    );
    focused.handle_key(KeyCode::Left.into(), &[]);
    assert_eq!(parked_screen(&mut focused, &[], Some(&command)), grouped);
    assert!(view.toggle_disclosure_at(&[], /*column*/ 4, /*row*/ 0));
    let opened = parked_screen(&mut view, &[], Some(&command));
    view.begin_selection(&[], /*column*/ 12, /*row*/ 1, /*clicks*/ 2);
    for id in ["first", "second"] {
        command.complete_call(
            id,
            crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, String::new()),
            std::time::Duration::ZERO,
        );
    }
    let cells: &[Arc<dyn HistoryCell>] = &[Arc::new(command)];
    assert_eq!(parked_screen(&mut view, cells, /*active*/ None), opened);
    assert!(view.toggle_disclosure_at(cells, /*column*/ 4, /*row*/ 0));
    assert_eq!(
        parked_screen(&mut view, cells, /*active*/ None).trim(),
        "⌕ Explored files"
    );
    view.jump_to_latest();
    view.handle_key(KeyCode::F(4).into(), cells);
    view.handle_key(KeyCode::Enter.into(), cells);
    assert!(parked_screen(&mut view, cells, /*active*/ None).contains("Searched for FIXME in src"));
    insta::assert_snapshot!(format!("{first}\n{grouped}\n{opened}"), @r"
        ⌕ Searching for TODO in src
        ⌕ 2 tool calls · Searching for FIXME
        ▾ 2 tool calls · Searching for FIXME
          Searching for TODO in src
          Searching for FIXME in src
    ");

    let mut view = TranscriptView::default();
    let refusal = crate::exec_cell::CommandOutput::from_execution(
        codex_app_server_protocol::CommandExecutionStatus::Declined,
        /*exit_code*/ None,
        CommandExecutionSource::Agent,
        /*output*/ None,
    );
    declined.complete_call("first", refusal.clone(), std::time::Duration::ZERO);
    let mixed = parked_screen(&mut view, &[], Some(&declined));
    declined.complete_call("second", refusal, std::time::Duration::ZERO);
    let heading = declined.display_lines(/*width*/ 80)[0].to_string();
    let cells: &[Arc<dyn HistoryCell>] = &[Arc::new(declined)];
    let summary = parked_screen(&mut view, cells, /*active*/ None);
    insta::assert_snapshot!(format!("{}\n{}\n{heading}", mixed.trim(), summary.trim()), @r"
        ⌕ 2 tool calls · 1 declined · Search
        ▸ Declined 2 commands
        • Declined
    ");
}
