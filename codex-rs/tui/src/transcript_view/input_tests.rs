//! Mouse gestures preserve selection anchors and accumulate fractional transcript scrolling.

use super::*;
use crate::history_cell::AgentMarkdownCell;
use crate::markdown_render::preferences;
use crate::motion::MotionMode;
use crate::transcript_view::tests;
use pretty_assertions::assert_eq;

#[test]
fn mouse_scroll_speed_scales_rows_and_accumulates_fractional_movement() {
    use crate::history_cell::PlainHistoryCell;
    use crate::transcript_view::tests::text;

    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(PlainHistoryCell::new(
        (1..=24).map(|row| format!("row {row:02}").into()).collect(),
    ))];
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 12, /*height*/ 4,
    );
    let mut frames = Vec::new();
    for (speed, deltas) in [
        (None, vec![-1, 1]),
        (Some(0.5), vec![0, -1, 0, 0, 1]),
        (Some(1.5), vec![-1, -2, 1, 2]),
        (Some(3.0), vec![-3, 3]),
    ] {
        let mut view = TranscriptView::default();
        if let Some(speed) = speed {
            view.mouse_scroll_speed = speed;
        }
        let mut buffer = Buffer::empty(area);
        view.render(area, &mut buffer, &cells);
        view.scroll(&cells, /*rows*/ -8);
        view.render(area, &mut buffer, &cells);
        let (index, mut row) = view.start(&cells);
        let up_events = deltas.len().div_ceil(2);
        for (event_index, delta) in deltas.into_iter().enumerate() {
            let kind = if event_index < up_events {
                MouseEventKind::ScrollUp
            } else {
                MouseEventKind::ScrollDown
            };
            view.handle_mouse(mouse(kind, /*column*/ 1, /*row*/ 1), &cells);
            row = row.saturating_add_signed(delta);
            assert_eq!(view.start(&cells), (index, row));
            view.render(area, &mut buffer, &cells);
            if event_index + 1 == up_events {
                frames.push(format!(
                    "speed {speed:?}, {up_events} up events:\n{}",
                    text(&buffer)
                ));
            }
        }
    }
    insta::assert_snapshot!(frames.join("\n\n"));
}

#[test]
fn decimal_mouse_scroll_speeds_preserve_whole_rows() {
    use crate::history_cell::PlainHistoryCell;

    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(PlainHistoryCell::new(
        (1..=120)
            .map(|row| format!("row {row:03}").into())
            .collect(),
    ))];
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 12, /*height*/ 4,
    );
    for speed in [0.1, 0.3] {
        let mut view = TranscriptView {
            mouse_scroll_speed: speed,
            ..TranscriptView::default()
        };
        view.render(area, &mut Buffer::empty(area), &cells);
        view.scroll(&cells, /*rows*/ -40);
        let (index, row) = view.start(&cells);
        for (kind, direction) in [
            (MouseEventKind::ScrollUp, -1),
            (MouseEventKind::ScrollDown, 1),
        ] {
            let (_, start_row) = view.start(&cells);
            for event in 1..=100 {
                view.handle_mouse(mouse(kind, /*column*/ 1, /*row*/ 1), &cells);
                let rows = (f64::from(event) * speed).floor() as isize * direction;
                assert_eq!(
                    view.start(&cells),
                    (index, start_row.saturating_add_signed(rows))
                );
            }
        }
        assert_eq!(view.start(&cells), (index, row));
    }
}

#[test]
fn fractional_mouse_scroll_does_not_pause_following_until_a_row_moves() {
    let (mut view, cells) = transcript(
        "one\n\ntwo\n\nthree\n\nfour\n\nfive\n\nsix",
        /*width*/ 12,
    );
    view.mouse_scroll_speed = 0.5;
    view.handle_mouse(
        mouse(MouseEventKind::ScrollUp, /*column*/ 4, /*row*/ 1),
        &cells,
    );
    assert!(view.is_following());
    view.handle_mouse(
        mouse(MouseEventKind::ScrollUp, /*column*/ 4, /*row*/ 1),
        &cells,
    );
    assert!(!view.is_following());
}

fn transcript(markdown: &str, width: u16) -> (TranscriptView, Vec<Arc<dyn HistoryCell>>) {
    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(AgentMarkdownCell::new(
        markdown.into(),
        std::path::Path::new("/"),
    ))];
    let mut view = TranscriptView::default();
    let area = Rect::new(/*x*/ 2, /*y*/ 1, width, /*height*/ 8);
    view.render(area, &mut Buffer::empty(area), &cells);
    (view, cells)
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn an_older_page_between_clicks_keeps_the_last_reply_under_the_pointer() {
    for (page, prefetch) in [("1\n2", true), ("1\n2\n3\n4\n5\n6\n7\n8", false)] {
        let mut cells = vec![tests::cell("Alpha\nBeta")];
        let (mut view, _) = tests::partial_chat(&cells, /*rows*/ 6);
        view.history = TranscriptHistoryState::LoadingOlder;
        view.scroll(&cells, /*rows*/ -1);
        tests::chat(&mut view, &cells, /*rows*/ 6);
        let click = |kind| mouse(kind, /*column*/ 1, /*row*/ 5);
        let press = click(MouseEventKind::Down(MouseButton::Left));
        view.handle_mouse(press, &cells);
        view.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)), &cells);
        tests::chat(&mut view, &cells, /*rows*/ 6);
        cells.insert(/*index*/ 0, tests::cell(page));
        view.history_loaded(&cells, 0..1);
        view.history = TranscriptHistoryState::Partial;
        view.reveal_older_page(&cells, 0..1, MotionMode::Animated, /*active*/ None);
        assert_eq!(view.needs_history(&cells), prefetch);
        if prefetch {
            view.history = TranscriptHistoryState::LoadingOlder;
        }
        tests::chat(&mut view, &cells, /*rows*/ 6);
        view.last_click.as_mut().unwrap().0 = std::time::Instant::now();
        view.handle_mouse(press, &cells);
        assert_eq!(view.selected_text(&cells).as_deref(), Some("Beta"));
    }
}

#[test]
fn partial_history_selection_tracks_the_painted_rows() {
    for (height, resized) in [(2, 3), (6, 7), (6, 5), (6, 0)] {
        let mut cells = vec![tests::cell("First\nSecond")];
        let (mut view, frame) = tests::partial_chat(&cells, height);
        view.copy_on_select = true;
        let down = MouseEventKind::Down(MouseButton::Left);
        let mut event = mouse(down, /*column*/ 0, /*row*/ 0);
        if height > 2 {
            assert!(view.handle_mouse(event, &cells).is_none());
            event.row = height - 2;
            cells.push(tests::cell("Arriving"));
        }
        view.handle_mouse(event, &cells);
        let pressed = tests::chat(&mut view, &cells, height + 1);
        assert!(pressed.content.starts_with(&frame.content));
        event.kind = MouseEventKind::Drag(MouseButton::Left);
        event.column = 5;
        view.handle_mouse(event, &cells);
        let selected = tests::chat(&mut view, &cells, resized);
        cells.insert(/*index*/ 0, tests::cell("Older"));
        view.history_loaded(&cells, 0..1);
        view.history = TranscriptHistoryState::Complete;
        assert_eq!(tests::chat(&mut view, &cells, resized), selected);
        tests::chat(&mut view, &cells, height);
        event.kind = MouseEventKind::Up(MouseButton::Left);
        let action = view.handle_mouse(event, &cells);
        assert!(matches!(action, Some(ViewAction::CopyOnSelect(s)) if s == "First"));
    }
}

#[test]
fn partial_history_multiline_drag_survives_height_changes() {
    let cells = vec![tests::cell("First\nSecond\nThird\nFourth")];
    let (mut view, _) = tests::partial_chat(&cells, /*rows*/ 8);
    view.copy_on_select = true;
    let down = MouseEventKind::Down(MouseButton::Left);
    view.handle_mouse(mouse(down, /*column*/ 0, /*row*/ 4), &cells);
    let drag = MouseEventKind::Drag(MouseButton::Left);
    let mut event = mouse(drag, /*column*/ 6, /*row*/ 5);
    view.handle_mouse(event, &cells);
    for rows in [8, 7, 8] {
        tests::chat(&mut view, &cells, rows);
        assert_eq!(view.selected_text(&cells).as_deref(), Some("First\nSecond"));
    }
    event.kind = MouseEventKind::Up(MouseButton::Left);
    let action = view.handle_mouse(event, &cells);
    assert!(matches!(action, Some(ViewAction::CopyOnSelect(s)) if s == "First\nSecond"));
}

#[test]
fn partial_history_selection_includes_pages_loaded_before_and_after_press() {
    for rows in [2, 6] {
        let mut cells = vec![tests::cell("Recent")];
        let (mut view, _) = tests::partial_chat(&cells, rows);
        cells.insert(/*index*/ 0, tests::cell("Middle"));
        view.history_page_loaded(&cells, 0..1, /*inserted_images*/ None);
        let down = MouseEventKind::Down(MouseButton::Left);
        view.handle_mouse(mouse(down, /*column*/ 6, rows - 1), &cells);
        cells.insert(/*index*/ 0, tests::cell("Oldest"));
        view.history_page_loaded(&cells, 0..1, /*inserted_images*/ None);
        let drag = MouseEventKind::Drag(MouseButton::Left);
        view.handle_mouse(mouse(drag, /*column*/ 0, /*row*/ 0), &cells);
        while view.tick_selection(&cells) {
            // The composer measures with and without the copy feedback separator.
            tests::chat(&mut view, &cells, rows + 1);
            tests::chat(&mut view, &cells, rows);
        }
        let copied = view.selected_text(&cells);
        assert_eq!(copied.as_deref(), Some("Oldest\nMiddle\nRecent"));
    }
}

#[test]
fn hover_links_match_wrapped_click_targets_and_refresh_after_scrolling() {
    let (mut view, cells) = transcript(
        "before [wide 界 wrapped label](https://example.com) after\n\nplain\n\nmore\n\nlast",
        /*width*/ 12,
    );
    let area = view.area;
    view.jump_to_beginning(&cells);
    view.render(area, &mut Buffer::empty(area), &cells);
    let mut targets = Vec::new();
    for row in area.y..area.bottom() {
        for column in area.x..area.right() {
            if let Some(url) = view.link_at(column, row) {
                targets.push((column, row, url));
            }
        }
    }
    assert!(!targets.is_empty());
    assert!(targets.iter().any(|(_, row, _)| *row != targets[0].1));
    let linked_cells = targets
        .iter()
        .map(|&(x, y, _)| ScreenPosition::new(x, y))
        .collect::<Vec<_>>();
    for (column, row, url) in &targets {
        let hovered = view
            .link_areas_at(ScreenPosition::new(*column, *row))
            .into_iter()
            .flat_map(Rect::positions)
            .collect::<Vec<_>>();
        assert_eq!(hovered, linked_cells);
        let action = view.handle_mouse(
            MouseEvent {
                modifiers: KeyModifiers::CONTROL,
                ..mouse(MouseEventKind::Down(MouseButton::Left), *column, *row)
            },
            &cells,
        );
        let actual = match action {
            Some(ViewAction::OpenLink(url)) => Some(url),
            _ => None,
        };
        assert_eq!(actual.as_ref(), Some(url));
    }
    assert_eq!(view.link_at(area.x - 1, area.y), None);
    assert_eq!(view.link_at(area.right(), area.y), None);
    view.scroll(&cells, /*rows*/ 20);
    view.render(area, &mut Buffer::empty(area), &cells);
    assert!(
        targets
            .iter()
            .any(|(column, row, _)| view.link_at(*column, *row).is_none())
    );
}

#[test]
fn hovering_a_streamed_link_after_resize_includes_already_emitted_rows() {
    preferences::set_document_links(preferences::DocumentLinks::Local);
    let mut stream = crate::streaming::controller::StreamController::new(
        /*width*/ Some(12),
        std::path::Path::new("/"),
        HistoryRenderMode::Rich,
    );
    stream.push("[x][id]\n\n[first part second part](./guide.md)\n\n[again](./guide.md)\n");
    let first = stream.on_commit_tick_batch(/*max_lines*/ 3).0.unwrap();
    // Resolving an earlier reference changes the link order but not the wrap.
    stream.push("\n[id]: ./guide.md\n");
    stream.set_width(Some(13));
    let rest = stream.on_commit_tick_batch(usize::MAX).0.unwrap();

    let cells: Vec<Arc<dyn HistoryCell>> = vec![first.into(), rest.into()];
    let mut view = TranscriptView {
        document_links: true,
        ..TranscriptView::default()
    };
    let buf = tests::render(&mut view, &cells, /*width*/ 15, /*height*/ 8);
    let hover = |symbol: &str| {
        let hit = buf
            .area
            .positions()
            .find(|&p| buf[p].symbol() == symbol)
            .unwrap();
        view.link_areas_at(hit)
    };
    let areas = hover("o");
    assert_eq!(areas, hover("f"));
    let highlighted = areas
        .into_iter()
        .flat_map(Rect::positions)
        .map(|p| buf[p].symbol())
        .collect::<String>();
    insta::assert_snapshot!(highlighted, @"first partsecond part");
}

#[test]
fn hovering_a_wrapped_link_only_highlights_that_occurrence() {
    let url = "https://example.com/docs";
    let label = format!("[first **link** wraps over two rows]({url})");
    for text in [
        format!("{url}\n\n{url}"),
        format!("שלום {url} סוף\n\nשלום {url} סוף"),
        format!("{label}\n\n{label}"),
        format!("| URL |\n| --- |\n| {url} |\n| {url} |"),
        format!("|{label}|A|B|\n|---|---|---|\n|1|release_notes|a|\n|2|release_notes|b|"),
    ] {
        let (mut view, cells) = transcript(&text, /*width*/ 20);
        view.bidi_layout = true;
        let mut area = view.area;
        area.height = 40;
        view.render(area, &mut Buffer::empty(area), &cells);
        let links = view
            .area
            .positions()
            .filter(|p| view.link_at(p.x, p.y).is_some())
            .collect::<Vec<_>>();
        let first = view.link_areas_at(links[0]);
        let second = view.link_areas_at(*links.last().unwrap());
        assert!(first[0].y < first.last().unwrap().y);
        assert!(second[0].y < second.last().unwrap().y);
        let hovered = first
            .into_iter()
            .chain(second)
            .flat_map(Rect::positions)
            .collect::<Vec<_>>();
        assert_eq!(hovered, links);
    }
}

fn highlighted_text(view: &mut TranscriptView, cells: &[Arc<dyn HistoryCell>]) -> String {
    let mut buf = Buffer::empty(view.area);
    let render = || view.render(view.area, &mut buf, cells);
    crate::terminal_palette::with_test_default_colors(/*colors*/ None, render);
    let mut text = String::new();
    for point in buf.area.positions() {
        let cell = &buf[point];
        if cell.modifier.contains(Modifier::REVERSED) {
            text.push_str(cell.symbol());
        } else if cell.modifier.contains(Modifier::BOLD) && view.raw_link_at(point).is_some() {
            text.push_str(&format!("[{}]", cell.symbol()));
        }
    }
    crate::terminal_hyperlinks::strip_osc8(&text)
}

#[test]
fn select_cursor_stands_out_on_only_the_current_wrapped_link() {
    use KeyCode::*;

    let url = "https://example.com/notes";
    let (mut view, cells) = transcript(&format!("See {url}\n\n{url}"), /*width*/ 16);
    assert!(view.begin_select_mode(&cells));
    let mut frames = vec![highlighted_text(&mut view, &cells)];
    for key in [Right, Up, Char('v'), Esc, Char('g')] {
        view.handle_key(key.into(), &cells);
        frames.push(highlighted_text(&mut view, &cells));
    }
    insta::assert_snapshot!(frames.join(" | "), @"https://exampl[e].com/notes | https://example[.]com/notes | h[t]tps://example.com/notes | t | h[t]tps://example.com/notes | S");
}

#[test]
fn select_enter_opens_the_keyboard_cursor_link_unless_text_is_marked() {
    let (mut view, cells) = transcript(
        "[first](https://example.com/one) [wide 界 wrapped label](https://example.com/two)",
        /*width*/ 14,
    );
    assert!(view.begin_select_mode(&cells));
    view.handle_key(KeyCode::Char('g').into(), &cells);
    view.handle_key(KeyCode::Char('e').into(), &cells);
    view.render(view.area, &mut Buffer::empty(view.area), &cells);
    let other = view
        .area
        .positions()
        .find(|p| view.link_at(p.x, p.y).as_deref() == Some("https://example.com/two"))
        .expect("second link");
    view.handle_mouse(mouse(MouseEventKind::Moved, other.x, other.y), &cells);

    let footer = view
        .footer_with_navigation(/*width*/ 32, crate::motion::MotionMode::Reduced, "")
        .unwrap();
    insta::assert_snapshot!(footer.text.to_string(), @"enter open link · q close");
    assert!(matches!(
        view.handle_key(KeyCode::Enter.into(), &cells),
        Some(ViewAction::OpenLink(url)) if url == "https://example.com/one"
    ));
    assert!(view.is_select_mode());

    view.handle_key(KeyCode::Char('v').into(), &cells);
    assert!(matches!(
        view.handle_key(KeyCode::Enter.into(), &cells),
        Some(ViewAction::CopyAndFollow(text)) if text == "t"
    ));
}

#[test]
fn agent_activity_underlines_the_full_wrapped_label() {
    use codex_app_server_protocol::SubAgentActivityKind;
    use codex_app_server_protocol::ThreadItemPayload;
    use ratatui::style::Modifier;

    let cell = crate::multi_agents::sub_agent_activity_history_cell(
        &ThreadItemPayload::SubAgentActivity {
            id: "spawn".into(),
            kind: SubAgentActivityKind::Started,
            agent_thread_id: codex_protocol::ThreadId::new().to_string(),
            agent_path: "/root/reviewer/verify_the_sidebar_layout".into(),
            model: None,
            reasoning_effort: None,
        },
    )
    .expect("agent activity");
    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(cell)];
    let mut view = TranscriptView {
        agent_links: Some(crate::backend_id::BackendId::new()),
        ..Default::default()
    };
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 22, /*height*/ 5,
    );
    let mut buffer = Buffer::empty(area);
    view.render(area, &mut buffer, &cells);
    let picture = buffer
        .content
        .chunks(usize::from(area.width))
        .filter_map(|row| {
            let text: String = row.iter().map(ratatui::buffer::Cell::symbol).collect();
            let marks: String = row
                .iter()
                .map(|cell| {
                    if cell.modifier.contains(Modifier::UNDERLINED) {
                        '^'
                    } else {
                        ' '
                    }
                })
                .collect();
            (!text.trim().is_empty()).then(|| format!("{}\n{}", text.trim_end(), marks.trim_end()))
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(picture);
    assert!(view.begin_select_mode(&cells));
    insta::assert_snapshot!(highlighted_text(&mut view, &cells), @"`/root/reviewer/verify_the_sidebar_lay[o]ut`");
}

#[test]
fn terminal_file_links_resolve_visible_document_labels_without_reading_files() {
    use crate::custom_terminal::osc8_hyperlink_parts;
    use codex_utils_path_uri::PathUri;

    preferences::set_document_links(preferences::DocumentLinks::Local);
    let root = if cfg!(windows) {
        "file:///C:"
    } else {
        "file://"
    };
    let cwd = PathUri::parse(&format!("{root}/project")).unwrap();
    let (mut view, cells) = transcript(
        &format!(
            "[Report](../Draft%20%231.html) [Source](./lib.rs#L42) [Data]({root}/.cache/no-ext) \
             [Installer](./setup.command) [Package](./setup.pkg) [Windows](./setup.msix) \
             [Gzip](./bundle.tgz) [XZ](./bundle.tar.xz) [PDF](./report.pdf)"
        ),
        /*width*/ 48,
    );
    view.document_links = true;
    let mut buf = Buffer::empty(view.area);
    view.render(view.area, &mut buf, &cells);
    let original = tests::text(&buf);
    view.paint_terminal_file_links(&mut buf, &cwd, FileLinkHost::Pane);
    assert_eq!(
        crate::terminal_hyperlinks::strip_osc8(&tests::text(&buf)),
        original
    );
    let mut links = Vec::<(String, &str)>::new();
    for cell in &buf.content {
        if let Some((url, symbol)) = osc8_hyperlink_parts(cell.symbol()) {
            if let Some((label, last)) = links.last_mut()
                && *last == url
            {
                label.push_str(symbol);
            } else {
                links.push((symbol.to_string(), url));
            }
        }
    }
    let summary = links
        .into_iter()
        .map(|(label, url)| format!("{label} → {}", url.strip_prefix(root).unwrap()))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(summary, @"
    Report → /Draft%20%231.html
    Source → /project/lib.rs
    Data → /.cache/no-ext
    PDF → /project/report.pdf
    ");
    #[cfg(unix)]
    {
        let mut mux = Buffer::empty(view.area);
        view.render(view.area, &mut mux, &cells);
        view.paint_terminal_file_links(&mut mux, &cwd, FileLinkHost::Named("build-host".into()));
        let first = mux
            .content
            .iter()
            .find_map(|cell| osc8_hyperlink_parts(cell.symbol()));
        assert_eq!(first, Some(("file://build-host/Draft%20%231.html", "R")));
    }
}

#[test]
fn transcript_file_clicks_use_the_target_and_keep_source_locations_in_the_reader() {
    use crate::sidebar_file::transcript_action;

    preferences::set_document_links(preferences::DocumentLinks::Local);
    let (mut view, cells) = transcript(
        "[README.md](./Q4%20Report.HTM) [Source](./index.html#L3) [Code](lib.rs) \
         [Notes](docs.md) [Data](data.csv) [Plot](plot.png) [Demo](demo.gif) \
         [Movie](clip.mp4) [Slides](slides.pptx) [PDF](file.pdf) [Zip](out.tar.gz) \
         [Installer](setup.exe) [Package](setup.pkg) [Windows](setup.MSIX) \
         [Gzip](bundle.tgz) [XZ](bundle.TAR.xz) [Other](file.unknown)",
        /*width*/ 120,
    );
    view.document_links = true;
    view.render(view.area, &mut Buffer::empty(view.area), &cells);
    let regions: Vec<_> = view
        .visible_document_links()
        .map(|(area, _)| area)
        .collect();
    let mut actions = Vec::new();
    for area in regions {
        view.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), area.x, area.y),
            &cells,
        );
        let Some(ViewAction::OpenDocument(link)) = view.handle_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), area.x, area.y),
            &cells,
        ) else {
            panic!("expected a document at {area:?}");
        };
        let destination = |images| {
            transcript_action(&link, images)
                .map_or_else(|| "Sidebar".to_string(), |action| format!("{action:?}"))
        };
        let mut line = format!("{} → {}", link.path, destination(true));
        if destination(true) != destination(false) {
            line.push_str(&format!(" ({} without graphics)", destination(false)));
        }
        actions.push(line);
    }
    insta::assert_snapshot!(actions.join("\n"), @"
    ./Q4 Report.HTM → OpenBrowser
    ./index.html → Sidebar
    lib.rs → Sidebar
    docs.md → Sidebar
    data.csv → Sidebar
    plot.png → Sidebar (OpenDefault without graphics)
    demo.gif → OpenDefault
    clip.mp4 → OpenDefault
    slides.pptx → OpenDefault
    file.pdf → OpenDefault
    out.tar.gz → Reveal
    setup.exe → Reveal
    setup.pkg → Reveal
    setup.MSIX → Reveal
    bundle.tgz → Reveal
    bundle.TAR.xz → Reveal
    file.unknown → Sidebar
    ");
}

#[test]
fn workspace_file_links_show_the_title_with_subtle_hover_and_open_the_same_location() {
    use crate::markdown_render::FileLink;
    use crate::markdown_render::SourceLocation;
    use ratatui::style::Modifier;

    preferences::set_document_links(preferences::DocumentLinks::Local);
    let (mut view, cells) = transcript(
        "[Guide](./guide.md#L3C2) and [](./guide.md#L3C2)",
        /*width*/ 32,
    );
    view.document_links = true;
    let area = view.area;
    let mut idle = Buffer::empty(area);
    view.render(area, &mut idle, &cells);
    let title = ScreenPosition::new(area.x + 3, area.y);
    let path = ScreenPosition::new(area.x + 13, area.y);
    let targets = view
        .visible_document_links()
        .map(|(rect, destination)| {
            let label = rect
                .positions()
                .map(|point| idle[point].symbol())
                .collect::<String>();
            (label, destination)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        targets,
        vec![
            ("Guide".to_string(), "./guide.md"),
            ("./guide.md:3:2".to_string(), "./guide.md")
        ]
    );
    let mut observations = vec![
        crate::transcript_view::tests::text(&idle)
            .trim()
            .to_string(),
    ];

    let find_hit = (title.x + 1, title.y);
    for (name, point) in [("title", title), ("filename", path)] {
        let mut hovered = idle.clone();
        hovered[find_hit].modifier.insert(Modifier::REVERSED);
        TranscriptView::paint_link_hover(&mut hovered, &view.link_areas_at(point));
        observations.push(format!(
            "{name}: underline={}, hover reversed={}, background unchanged={}, Find hit={:?}",
            hovered[point].modifier.contains(Modifier::UNDERLINED),
            hovered[point].modifier.contains(Modifier::REVERSED),
            hovered[point].bg == idle[point].bg,
            hovered[find_hit].modifier,
        ));
        view.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), point.x, point.y),
            &cells,
        );
        let Some(ViewAction::OpenDocument(link)) = view.handle_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), point.x, point.y),
            &cells,
        ) else {
            panic!("{name} click should open a document");
        };
        assert_eq!(
            link,
            FileLink {
                path: "./guide.md".to_string(),
                location: Some(SourceLocation::single(/*line*/ 3, Some(2))),
                environment: None,
            },
        );
    }
    insta::assert_snapshot!(observations.join("\n"), @"
    • Guide and ./guide.md:3:2
    title: underline=false, hover reversed=false, background unchanged=true, Find hit=UNDERLINED | REVERSED
    filename: underline=false, hover reversed=false, background unchanged=true, Find hit=UNDERLINED | REVERSED
    ");
    assert!(view.begin_select_mode(&cells));
    view.handle_key(KeyCode::Char('g').into(), &cells);
    insta::assert_snapshot!(highlighted_text(&mut view, &cells), @"[G]uide");
}

#[test]
fn shift_click_extends_a_double_clicked_word_in_both_directions() {
    let (mut view, cells) = transcript("alpha beta gamma", /*width*/ 24);
    let area = view.area;
    let mut buffer = Buffer::empty(area);
    for _ in 0..2 {
        if let Some((at, ..)) = &mut view.last_click {
            *at = std::time::Instant::now();
        }
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            view.handle_mouse(mouse(kind, /*column*/ 11, /*row*/ 1), &cells);
            view.render(area, &mut buffer, &cells);
        }
    }
    assert_eq!(view.selected_text(&cells).as_deref(), Some("beta"));

    let mut frames = Vec::new();
    for (column, expected) in [(17, "beta gamma"), (5, "alpha beta"), (17, "beta gamma")] {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let action = view.handle_mouse(
                MouseEvent {
                    modifiers: KeyModifiers::SHIFT,
                    ..mouse(kind, column, /*row*/ 1)
                },
                &cells,
            );
            assert!(matches!(action, Some(ViewAction::Changed)));
            view.render(area, &mut buffer, &cells);
            assert_eq!(view.selected_text(&cells).as_deref(), Some(expected));
        }
        frames.push(format!("{buffer:?}"));
    }
    // An ordinary click after extending still starts a fresh, empty selection.
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        view.handle_mouse(mouse(kind, /*column*/ 17, /*row*/ 1), &cells);
    }
    assert_eq!(view.selected_text(&cells), None);
    insta::assert_snapshot!(frames.join("\n\n"));
}

#[test]
fn shift_click_preserves_selection_units_and_allows_dragging() {
    for (clicks, expected) in [(1, "beta gam"), (3, "alpha beta gamma")] {
        let (mut view, cells) = transcript("alpha beta gamma", /*width*/ 24);
        view.begin_selection(&cells, /*column*/ 10, /*row*/ 1, clicks);
        view.handle_mouse(
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                /*column*/ 14,
                /*row*/ 1,
            ),
            &cells,
        );
        view.handle_mouse(
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                /*column*/ 14,
                /*row*/ 1,
            ),
            &cells,
        );
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let column = if matches!(kind, MouseEventKind::Down(_)) {
                16
            } else {
                18
            };
            view.handle_mouse(
                MouseEvent {
                    modifiers: KeyModifiers::SHIFT,
                    ..mouse(kind, column, /*row*/ 1)
                },
                &cells,
            );
        }
        assert_eq!(view.selected_text(&cells).as_deref(), Some(expected));
    }
}

#[test]
fn ordinary_click_opens_bare_and_markdown_links_on_release() {
    for (markdown, destination) in [
        ("https://example.com/docs", "https://example.com/docs"),
        (
            "[docs](https://example.com/docs)",
            "https://example.com/docs",
        ),
        (
            "[other thread](codex://threads/019e60fc-0518-7c21-9596-980fe97225ba)",
            "codex://threads/019e60fc-0518-7c21-9596-980fe97225ba",
        ),
    ] {
        for width in [12, 60] {
            let (mut view, cells) = transcript(markdown, width);
            let down = mouse(
                MouseEventKind::Down(MouseButton::Left),
                /*column*/ 4,
                /*row*/ 1,
            );
            assert!(matches!(
                view.handle_mouse(down, &cells),
                Some(ViewAction::Changed)
            ));
            // Match the app's redraw before dispatching the next mouse event.
            let area = view.area;
            view.render(area, &mut Buffer::empty(area), &cells);
            let up = MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..down
            };
            let Some(ViewAction::OpenLink(url)) = view.handle_mouse(up, &cells) else {
                panic!("click should open {markdown}");
            };
            assert_eq!(
                (
                    url.as_str(),
                    view.selected_text(&cells),
                    view.is_following()
                ),
                (destination, None, true)
            );
            assert!(view.handle_mouse(up, &cells).is_none());
        }
    }
}

#[test]
fn same_cell_motion_on_a_table_link_does_not_select_a_glyph() {
    let (mut view, cells) = transcript(
        "| Name | Link |\n|---|---|\n| Manual | [guide](https://example.org) |",
        /*width*/ 40,
    );
    let area = view.area;
    let hit = area
        .positions()
        .find(|p| view.link_at(p.x, p.y).is_some())
        .expect("table link");
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
    ] {
        view.handle_mouse(mouse(kind, hit.x, hit.y), &cells);
        view.render(area, &mut Buffer::empty(area), &cells);
        assert_eq!(view.selected_text(&cells), None);
    }
    let up = mouse(MouseEventKind::Up(MouseButton::Left), hit.x, hit.y);
    assert!(matches!(
        view.handle_mouse(up, &cells),
        Some(ViewAction::OpenLink(_))
    ));
    assert!(view.is_following());
}

#[test]
fn selection_mouse_does_not_open_links() {
    for modifiers in [KeyModifiers::NONE, KeyModifiers::CONTROL] {
        let (mut view, cells) = transcript("[docs](https://example.com/docs)", /*width*/ 60);
        let down = MouseEvent {
            modifiers,
            ..mouse(
                MouseEventKind::Down(MouseButton::Left),
                /*column*/ 4,
                /*row*/ 1,
            )
        };
        assert!(matches!(
            view.handle_selection_mouse(down, &cells, /*patch_approval*/ None),
            Some(ViewAction::Changed)
        ));
        let area = view.area;
        view.render(area, &mut Buffer::empty(area), &cells);
        assert!(matches!(
            view.handle_selection_mouse(
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    ..down
                },
                &cells,
                /*patch_approval*/ None,
            ),
            Some(ViewAction::Changed)
        ));
        assert_eq!(view.selected_text(&cells), None);
    }
}

#[test]
fn dragging_a_link_selects_text_and_never_opens_it() {
    for return_to_origin in [false, true] {
        let (mut view, cells) = transcript(
            "[documentation](https://example.com/docs)",
            /*width*/ 60,
        );
        view.handle_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                /*column*/ 4,
                /*row*/ 1,
            ),
            &cells,
        );
        view.handle_mouse(
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                /*column*/ 7,
                /*row*/ 1,
            ),
            &cells,
        );
        assert_eq!(view.selected_text(&cells).as_deref(), Some("doc"));
        let column = if return_to_origin { 4 } else { 7 };
        let action = view.handle_mouse(
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                column,
                /*row*/ 1,
            ),
            &cells,
        );
        assert!(matches!(action, Some(ViewAction::Changed)));
        assert_eq!(
            view.selected_text(&cells).as_deref(),
            (!return_to_origin).then_some("doc")
        );
    }
}

#[test]
fn scrolling_or_releasing_elsewhere_cancels_link_activation() {
    for interruption in [
        mouse(MouseEventKind::ScrollUp, /*column*/ 4, /*row*/ 1),
        mouse(
            MouseEventKind::ScrollDown,
            /*column*/ 4,
            /*row*/ 1,
        ),
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            /*column*/ 5,
            /*row*/ 1,
        ),
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            /*column*/ 0,
            /*row*/ 0,
        ),
    ] {
        let (mut view, cells) = transcript("[docs](https://example.com/docs)", /*width*/ 60);
        view.handle_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                /*column*/ 4,
                /*row*/ 1,
            ),
            &cells,
        );
        assert!(!matches!(
            view.handle_mouse(interruption, &cells),
            Some(ViewAction::OpenLink(_))
        ));
        assert!(!matches!(
            view.handle_mouse(
                mouse(
                    MouseEventKind::Up(MouseButton::Left),
                    /*column*/ 4,
                    /*row*/ 1
                ),
                &cells
            ),
            Some(ViewAction::OpenLink(_))
        ));
    }
}

#[test]
fn modified_clicks_still_open_immediately() {
    for modifiers in [KeyModifiers::CONTROL, KeyModifiers::SUPER] {
        let (mut view, cells) = transcript("[docs](https://example.com/docs)", /*width*/ 60);
        let event = MouseEvent {
            modifiers,
            ..mouse(
                MouseEventKind::Down(MouseButton::Left),
                /*column*/ 4,
                /*row*/ 1,
            )
        };
        let Some(ViewAction::OpenLink(url)) = view.handle_mouse(event, &cells) else {
            panic!("modified click should open link");
        };
        assert_eq!(url, "https://example.com/docs");
        assert!(view.selection.is_none());
    }
}

#[test]
fn file_ranges_open_from_wrapped_prose_and_table_fragments() {
    use crate::markdown_render::sidebar_file_link;
    use crate::terminal_hyperlinks::ReaderLink;
    use ratatui::style::Modifier;

    preferences::set_document_links(preferences::DocumentLinks::Local);
    let left = "src/app/(auth)/search_results.tsx:42-44";
    let right = "src/components/search_filters.tsx#L5-L7";
    let explicit = format!("[{right}]({right})");
    let prose = format!("See ({left}).\n\n{explicit}");
    let table = format!("| File | Related |\n|---|---|\n| ({left}). | {explicit} |");
    for (source, width) in [(&prose, 36), (&table, 36), (&table, 54)] {
        let (mut view, cells) = transcript(source, width);
        view.document_links = true;
        let area = view.area;
        let mut selected = None;
        let mut hit_rows = [Vec::new(), Vec::new()];
        for (index, path) in [left, right].into_iter().enumerate() {
            selected = view.cycle_document_link(&cells, selected, /*forward*/ true);
            assert_eq!(selected, Some(index));
            let expected = sidebar_file_link(path).unwrap();
            let link = ReaderLink::Document(expected.clone());
            assert_eq!(view.document_link(&cells, index).as_ref(), Some(&link));
            let mut highlight = Buffer::empty(area);
            view.paint_document_link(&cells, index, &mut highlight);
            for y in area.y..area.bottom() {
                let mut first = None;
                for x in area.x..area.right() {
                    let hit = view.reader_link_at(x, y).as_ref() == Some(&link);
                    let focused = highlight[(x, y)].modifier.contains(Modifier::REVERSED);
                    assert_eq!(focused, hit, "focus at {x},{y} for {path} at width {width}");
                    if hit {
                        first.get_or_insert(x);
                    }
                }
                if let Some(x) = first {
                    let press = mouse(MouseEventKind::Down(MouseButton::Left), x, y);
                    let release = mouse(MouseEventKind::Up(MouseButton::Left), x, y);
                    view.handle_mouse(press, &cells);
                    assert!(matches!(view.handle_mouse(release, &cells),
                        Some(ViewAction::OpenDocument(file)) if file == expected));
                    hit_rows[index].push(y);
                }
            }
            assert!(hit_rows[index].len() >= 2, "expected wrapped {path}");
        }
        for (forward, index) in [(true, 0), (false, 1)] {
            selected = view.cycle_document_link(&cells, selected, forward);
            assert_eq!(selected, Some(index));
        }
        if width == 54 {
            // Both columns contribute a fragment to each of the first two rows.
            assert_eq!(hit_rows[0][..2], hit_rows[1][..2]);
        }
    }
}
