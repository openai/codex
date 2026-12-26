#![cfg(test)]
#![cfg(not(windows))]

use super::*;
use crate::app::owned_transcript::tests::buffer_text;
use crate::app::test_support::enable_side_retention;
use crate::app::test_support::side_frame;
use crate::app::tests::make_test_app_with_channels;
use crate::clipboard_copy::worker::PasteSource;
use crate::history_cell::AgentMarkdownCell;
use crate::keymap::KeymapContext;
use crate::markdown_render::preferences;
use codex_config::types::KeybindingSpec;
use codex_config::types::KeybindingsSpec;
use crossterm::event::MouseEvent;
use pretty_assertions::assert_eq;
use ratatui::layout::Size;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

#[tokio::test]
async fn sidebar_links_restore_hidden_and_unfocused_tabs_until_a_manual_switch() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    enable_side_retention(&mut app)?;
    app.local_settings.tui.animations = false;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let session = server.start_thread(&app.config).await?.session;
    let parent = session.thread_id;
    app.configure_test_session(session);
    let state = |app: &App| (app.visible_sidebar_tab(), app.panel_focus());
    let guide = app.open_preview(&mut tui, &mut server, "guide.md").await?;
    app.hide_sidebar(&mut tui, &mut server).await?;
    // A late file-link resolution must not take focus back from Conversation only.
    app.open_agents_overview(&server);
    app.focus_workspace_composer(&mut tui);
    let link = FileLink {
        path: "guide.md".into(),
        location: None,
        environment: None,
    };
    // The failed desktop request already queued its fallback before the next click.
    assert!(app.document_request_is_current(&tui, &server, parent, parent));
    let old = tokio::spawn(async {}).id();
    let current = tokio::spawn(async {});
    let current_id = current.id();
    app.sidebar_mut().desktop_click = Some(tokio_util::task::AbortOnDropHandle::new(current));
    let stale = AppEvent::OpenSidebarDocument {
        fallback_for: Some(old),
        backend_id: server.backend_id(),
        focused_thread: parent,
        source: parent,
        link: link.clone(),
    };
    Box::pin(app.handle_event(&mut tui, &mut server, stale)).await?;
    assert_eq!(
        app.sidebar()
            .unwrap()
            .desktop_click
            .as_ref()
            .unwrap()
            .abort_handle()
            .id(),
        current_id
    );
    app.open_document(&tui, &server, parent, link);
    let leader = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    for key in [leader, KeyCode::Char('o').into()] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    assert!(!app.agents_overview.workspace.is_open());
    let resolved = loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await?
            .expect("document resolver");
        if matches!(event, AppEvent::SidebarDocumentResolved { .. }) {
            break event;
        }
    };
    assert!(matches!(
        resolved,
        AppEvent::SidebarDocumentResolved { path: Ok(_), .. }
    ));
    Box::pin(app.handle_event(&mut tui, &mut server, resolved)).await?;
    assert_eq!(state(&app), (None, None));
    let notes = app.open_preview(&mut tui, &mut server, "notes.md").await?;
    let image = app
        .open_preview(&mut tui, &mut server, "figure.png")
        .await?;
    // Closing a background tab leaves the current reader and its return path intact.
    app.close_sidebar_tab(&mut tui, &mut server, notes).await?;
    assert_eq!(app.visible_sidebar_tab(), Some(image));
    app.close_sidebar_tab(&mut tui, &mut server, image).await?;
    assert_eq!(
        app.sidebar()
            .unwrap()
            .hidden_content()
            .and_then(SidebarContent::tab),
        Some(guide)
    );

    app.restore_sidebar(&mut tui, &mut server).await?;
    app.focus_workspace_composer(&mut tui);
    let notes = app.open_preview(&mut tui, &mut server, "notes.md").await?;
    let image = app
        .open_preview(&mut tui, &mut server, "figure.png")
        .await?;
    app.close_sidebar_tab(&mut tui, &mut server, image).await?;
    assert_eq!(state(&app), (Some(notes), Some(PaneFocus::Sidebar)));
    app.close_sidebar_tab(&mut tui, &mut server, notes).await?;
    assert_eq!(state(&app), (Some(guide), Some(PaneFocus::Main)));

    let notes = app.open_preview(&mut tui, &mut server, "notes.md").await?;
    app.activate_sidebar_tab(&mut tui, &mut server, guide)
        .await?;
    app.activate_sidebar_tab(&mut tui, &mut server, notes)
        .await?;
    // The default Close Tab chord also works when there is no side chat.
    for key in [leader, KeyCode::Char('w').into()] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    assert_eq!(state(&app), (Some(guide), Some(PaneFocus::Sidebar)));
    app.zoomed_thread = Some(parent);
    let notes = app.open_preview(&mut tui, &mut server, "notes.md").await?;
    app.focus_workspace_composer(&mut tui);
    app.close_sidebar_tab(&mut tui, &mut server, notes).await?;
    let split = side_frame(&mut app, &mut tui, Size::new(140, 20))?;
    assert!(split.contains("guide.md"), "{split}");
    assert_eq!(app.panel_focus(), Some(PaneFocus::Main));
    server.shutdown().await?;
    Ok(())
}

#[test]
fn focused_markdown_link_opens_read_only_preview_only_with_workspace() -> Result<()> {
    // The reader and embedded app server load full configurations on this thread.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(Box::pin(document_preview_scenario()))
        })?
        .join()
        .expect("document preview test thread panicked")
}

async fn document_preview_scenario() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    app.config.features.disable(Feature::TuiWorkspace)?;
    app.local_settings.tui.animations = false;
    let dir = tempfile::tempdir()?;
    app.config.cwd =
        codex_utils_absolute_path::AbsolutePathBuf::try_from(dir.path().canonicalize()?)?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let session = server.start_thread(&app.config).await?.session;
    let parent = session.thread_id;
    app.configure_test_session(session);
    app.transcript_cells = vec![Arc::new(AgentMarkdownCell::new(
        "[Guide](./guide.md)".into(),
        dir.path(),
    ))];

    let size = Size::new(/*width*/ 120, /*height*/ 12);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    tui.terminal = crate::tui::Terminal::with_screen_size_and_cursor_position_for_test(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        size,
        Default::default(),
    );
    let link_press = |screen: &str, label: &str| {
        let (column, row) = screen
            .lines()
            .enumerate()
            .find_map(|(row, line)| {
                let byte = line.find(label)?;
                Some((line[..byte].width() as u16, row as u16))
            })
            .expect("the local link is visible");
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    };
    let screen = side_frame(&mut app, &mut tui, size)?;
    let press = link_press(&screen, "guide.md");
    let modified_press = MouseEvent {
        modifiers: KeyModifiers::CONTROL,
        ..press
    };
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(modified_press))).await?;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .all(|event| !matches!(event, AppEvent::OpenSidebarDocument { .. }))
    );
    assert_eq!(app.panel_focus(), None);

    app.local_settings.tui.keymap.pager.jump_bottom =
        Some(KeybindingsSpec::One(KeybindingSpec("ctrl-x end".into())));
    app.local_settings.tui.keymap.global.select_transcript =
        Some(KeybindingsSpec::One(KeybindingSpec("ctrl-x [".into())));
    app.local_settings.tui.keymap.list.move_down =
        Some(KeybindingsSpec::One(KeybindingSpec("ctrl-x j".into())));
    app.local_settings.tui.keymap.list.cancel =
        Some(KeybindingsSpec::One(KeybindingSpec("ctrl-x q".into())));
    enable_side_retention(&mut app)?;
    preferences::set_document_links(preferences::DocumentLinks::Local);
    let enabled = side_frame(&mut app, &mut tui, size)?;
    assert!(!enabled.contains("guide.md"));
    let press = link_press(&enabled, "Guide");
    let release = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        ..press
    };
    for mouse in [press, release] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(mouse))).await?;
    }
    let open = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, AppEvent::OpenSidebarDocument { .. }))
        .expect("plain click queues a document from the focused transcript");
    app.zoomed_thread = Some(parent);
    Box::pin(app.handle_event(&mut tui, &mut server, open)).await?;
    let mut next_document_event = async |resolved: bool| loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("document event arrives")
            .expect("document event sender");
        if (resolved && matches!(event, AppEvent::SidebarDocumentResolved { .. }))
            || (!resolved && matches!(event, AppEvent::SidebarDocumentLoaded { .. }))
        {
            break event;
        }
    };
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    let loading = side_frame(&mut app, &mut tui, size)?;
    assert!(loading.contains("Opening…"), "{loading}");

    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let error = side_frame(&mut app, &mut tui, Size::new(size.width, /*height*/ 24))?;
    let pane_text: String = error
        .lines()
        .filter_map(|line| line.split_once('│'))
        .map(|(_, pane)| pane.trim())
        .collect();
    let directory = dir.path().canonicalize()?;
    assert!(
        pane_text.contains(&format!("File not foundguide.mdin {}", directory.display())),
        "{error}"
    );

    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    insta::assert_snapshot!(visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 1), @"esc close · c copy path · p show path");

    Box::pin(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Char('p').into()),
    ))
    .await?;
    let revealed = side_frame(&mut app, &mut tui, size)?;
    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    let rows = (sidebar.y + 1..sidebar.bottom())
        .map(|row| visible_sidebar_row(&tui, sidebar, row))
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(
        rows[1..rows.len() - 1].join(""),
        directory.join("guide.md").to_string_lossy(),
        "{revealed}"
    );
    insta::assert_snapshot!(format!("{}\n{}", rows[0], rows.last().unwrap()), @"
    File path
    p/esc hide path · c copy path
    ");
    let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    assert_eq!(app.route_key_chord_event(&mut tui, prefix), None);
    let scroll = app
        .route_key_chord_event(&mut tui, KeyCode::Char('j').into())
        .and_then(|key| app.keymap.list.action_for(key));
    assert_eq!(scroll, Some(crate::keymap::ListAction::MoveDown));
    for key in [prefix, KeyCode::Char('q').into()] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    assert!(app.active_keymap_contexts().contains(KeymapContext::Pager));
    let dismissed = side_frame(&mut app, &mut tui, size)?;
    assert!(dismissed.contains("File not found"), "{dismissed}");
    assert_eq!(app.sidebar().unwrap().documents.len(), 1);

    std::fs::write(
        dir.path().join("guide.md"),
        format!(
            "# Guide\n\nFirst section.\n\n{}Last section.\n\n[Next](./notes.md)",
            "Middle.\n\n".repeat(12)
        ),
    )?;
    let path = FileLink {
        path: "guide.md".into(),
        location: None,
        environment: None,
    };
    app.open_document(&tui, &server, parent, path.clone());
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    let mut other_backend =
        Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    assert_ne!(other_backend.backend_id(), server.backend_id());
    Box::pin(app.handle_event(
        &mut tui,
        &mut other_backend,
        next_document_event(false).await,
    ))
    .await?;
    other_backend.shutdown().await?;
    let screen = side_frame(&mut app, &mut tui, Size::new(/*width*/ 76, /*height*/ 12))?;
    let strip = app
        .conversation_frame
        .sidebar_tab_strip()
        .expect("tab strip");
    let buffer = tui.terminal.previous_buffer();
    let strip_text = (strip.x..strip.right())
        .map(|x| buffer[(x, strip.y)].symbol())
        .collect::<String>();
    let tab = strip_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let visible = std::iter::once(tab.as_str())
        .chain(
            screen
                .lines()
                .map(str::trim)
                .filter(|row| row.ends_with("# Guide") || row.ends_with("First section."))
                .map(|row| row.rsplit('│').next().unwrap_or(row).trim()),
        )
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(visible, @"
    guide.md × + ›
    # Guide
    First section.
    ");
    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    assert!(!screen.contains("Back to bottom"), "{screen}");
    let gap = visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 3);
    let hints = visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 2);
    let actions = visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 1);
    insta::assert_snapshot!(format!("{gap:?}\n{hints}\n{actions}"), @r#"
    ""
    esc close · c copy path · p show path · ↑/↓ read · f3 find · Tab link
    ⌃x [ select
    "#);
    let scroll_up = std::mem::replace(
        &mut app.keymap.pager.scroll_up,
        vec![crate::key_hint::plain(KeyCode::Char('p'))],
    );
    let remapped = side_frame(&mut app, &mut tui, size)?;
    assert!(remapped.contains("c copy path"), "{remapped}");
    assert!(!remapped.contains("p show path"), "{remapped}");
    app.keymap.pager.scroll_up = scroll_up;
    let original_scroll = app.keymap.pager.scroll_down.clone();
    for key in [
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
    ] {
        app.keymap.pager.scroll_down = vec![KeyBinding::from_event(key)];
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
        let scrolled = side_frame(&mut app, &mut tui, size)?;
        assert_eq!(scrolled.contains("Tab link"), key.code != KeyCode::Tab);
        assert!(!scrolled.contains("# Guide"), "{scrolled}");
        assert!(!scrolled.contains("Back to bottom"), "{scrolled}");
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Home.into())))
            .await?;
        side_frame(&mut app, &mut tui, size)?;
    }
    app.keymap.pager.scroll_down = original_scroll;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Down.into())))
        .await?;
    let before_jump = side_frame(&mut app, &mut tui, size)?;
    let jump_top = std::mem::take(&mut app.keymap.pager.jump_top);
    let jump_bottom = std::mem::take(&mut app.keymap.pager.jump_bottom);
    for key in [
        KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
        assert_eq!(side_frame(&mut app, &mut tui, size)?, before_jump);
    }
    app.keymap.pager.jump_top = jump_top;
    app.keymap.pager.jump_bottom = jump_bottom;
    for key in [
        KeyCode::F(3),
        KeyCode::Char('e'),
        KeyCode::Char('g'),
        KeyCode::Char('g'),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key.into()))).await?;
    }
    let find = side_frame(&mut app, &mut tui, size)?;
    let footer = find
        .lines()
        .find_map(|line| line.find("Find: ").map(|start| line[start..].trim_end()))
        .expect("document Find editor");
    insta::assert_snapshot!(footer, @"Find: egg");
    app.focus_workspace_composer(&mut tui);
    assert_eq!(app.panel_focus(), Some(PaneFocus::Main));
    let parked = side_frame(&mut app, &mut tui, size)?;
    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    insta::assert_snapshot!(visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 1), @"Find: egg");
    assert!(!parked.contains("esc cancel"), "{parked}");
    let pane = app.sidebar_mut();
    pane.show(pane.visible_content().unwrap(), PaneFocus::Sidebar);
    assert!(side_frame(&mut app, &mut tui, size)?.contains("Find: egg"));

    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    let select = crossterm::event::KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
    app.local_settings.tui.keymap.global.select_transcript =
        Some(KeybindingsSpec::One(KeybindingSpec("f8".into())));
    enable_side_retention(&mut app)?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(select))).await?;
    side_frame(&mut app, &mut tui, size)?;
    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    let footer = visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 1);
    insta::assert_snapshot!(footer, @"m mark paragraph · q close");
    for key in [KeyCode::Char('v'), KeyCode::Right] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key.into()))).await?;
    }
    app.focus_workspace_composer(&mut tui);
    let parked = side_frame(&mut app, &mut tui, size)?;
    assert!(!parked.contains("q close"), "{parked}");
    let pane = app.sidebar_mut();
    pane.show(pane.visible_content().unwrap(), PaneFocus::Sidebar);
    assert!(side_frame(&mut app, &mut tui, size)?.contains("q close"));
    app.reconnect.offline = true;
    let copy = crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(copy))).await?,
        AppRunControl::Continue
    ));
    let pane = app.sidebar_mut();
    let document = match pane.visible_content().unwrap() {
        sidebar::SidebarContent::Document(id) => id,
        _ => unreachable!(),
    };
    pane.documents
        .get_mut(&document)
        .unwrap()
        .reader()
        .unwrap()
        .0
        .publish_primary(&mut tui, "visible preview");
    pane.show(
        sidebar::SidebarContent::Document(document),
        sidebar::PaneFocus::Main,
    );
    tui.clipboard.poll();
    tui.clipboard.advance(tui.frame_requester());
    assert!(tui.clipboard.is_busy(), "visible preview publishes PRIMARY");
    let pane = app.sidebar_mut();
    pane.documents
        .get_mut(&document)
        .unwrap()
        .reader()
        .unwrap()
        .0
        .publish_primary(&mut tui, "hidden preview");
    pane.show(
        sidebar::SidebarContent::Chooser,
        sidebar::PaneFocus::Sidebar,
    );
    tui.clipboard.poll();
    tui.clipboard.advance(tui.frame_requester());
    assert_eq!(tui.clipboard.copied_text(PasteSource::Clipboard), "Mi");
    assert_eq!(
        tui.clipboard.copied_text(PasteSource::Primary),
        "visible preview"
    );
    app.sidebar_mut().show(
        sidebar::SidebarContent::Document(document),
        sidebar::PaneFocus::Sidebar,
    );
    app.reconnect.offline = false;
    Box::pin(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Char('q').into()),
    ))
    .await?;
    let view = app.thread_views.current_mut();
    assert!(view.begin_transcript_selection());
    for key in [
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyCode::End.into(),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    let end = side_frame(&mut app, &mut tui, size)?;
    assert!(end.contains("Last section."), "{end}");

    std::fs::write(dir.path().join("notes.md"), "# Notes\n\n[Browse](./docs)")?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Tab.into())))
        .await?;
    side_frame(&mut app, &mut tui, size)?;
    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    let buffer = tui.terminal.previous_buffer();
    let highlighted = (sidebar.y + 1..sidebar.bottom() - 1)
        .flat_map(|y| (sidebar.x..sidebar.right()).map(move |x| &buffer[(x, y)]))
        .filter(|cell| cell.modifier.contains(Modifier::REVERSED))
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    insta::assert_snapshot!(highlighted, @"Next");
    let line = visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 1);
    assert!(line.starts_with("esc clear link"), "{line}");
    for key in [KeyCode::Esc, KeyCode::Tab] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key.into()))).await?;
        assert_eq!(app.sidebar().unwrap().documents.len(), 1);
    }

    for key in [KeyCode::Home, KeyCode::Enter] {
        assert!(
            Box::pin(app.handle_document_input(&mut tui, &mut server, &TuiEvent::Key(key.into())))
                .await
        );
    }
    assert_eq!(app.sidebar().unwrap().documents.len(), 1);
    let document = app.sidebar_mut().active_document().unwrap();
    let (view, _) = document.reader().unwrap();
    view.jump_to_latest();
    side_frame(&mut app, &mut tui, size)?;
    assert!(
        Box::pin(app.handle_document_input(
            &mut tui,
            &mut server,
            &TuiEvent::Key(KeyCode::Tab.into())
        ))
        .await
    );
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into())))
        .await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let two = side_frame(&mut app, &mut tui, size)?;
    assert!(
        two.lines()
            .any(|line| line.contains("guide.md") && line.contains("notes.md")),
        "{two}"
    );
    assert!(two.contains("# Notes"), "{two}");

    // A row is a literal filename, even when an independent preview points to the old parent.
    let docs = dir.path().join("docs");
    let listed = docs.join("examples.v1");
    let name = "docs/examples.v1/a #1.rs";
    let child = dir.path().join(name);
    std::fs::create_dir_all(docs.join("empty"))?;
    std::fs::create_dir(&listed)?;
    std::fs::write(&child, "old contents")?;
    let tab = app.open_preview(&mut tui, &mut server, name).await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    app.return_from_sidebar_link(&mut tui, &mut server, PaneFocus::Sidebar)
        .await?;
    std::fs::rename(&listed, dir.path().join("old"))?;
    std::fs::create_dir(&listed)?;
    std::fs::write(&child, [0xff])?;
    let click = async |app: &mut App, tui: &mut _, server: &mut _, label: &str| -> Result<()> {
        let press = link_press(&side_frame(app, tui, size)?, label);
        for kind in [press.kind, MouseEventKind::Up(MouseButton::Left)] {
            let event = TuiEvent::Mouse(MouseEvent { kind, ..press });
            Box::pin(app.handle_tui_event(tui, server, event)).await?;
        }
        Ok(())
    };
    click(&mut app, &mut tui, &mut server, "Browse").await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    side_frame(&mut app, &mut tui, size)?;
    let sidebar = app.conversation_frame.panel_area().unwrap();
    let rows = (sidebar.y..sidebar.bottom())
        .map(|row| visible_sidebar_row(&tui, sidebar, row))
        .filter(|line| line.contains('▸'))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(rows, @"
    › ▸ empty
    ▸ examples.v1
    ");
    let browsing = app.visible_sidebar_tab();
    let tab_count = app.sidebar().unwrap().documents.len();
    app.focus_workspace_composer(&mut tui);
    click(&mut app, &mut tui, &mut server, "examples.v1").await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    assert!(side_frame(&mut app, &mut tui, size)?.contains("› · a #1.rs"));
    assert_eq!(app.visible_sidebar_tab(), browsing);
    let footer = visible_sidebar_row(&tui, sidebar, sidebar.bottom() - 2);
    insta::assert_snapshot!(footer, @"⌫ back · enter open · c copy path");
    let enter = KeyCode::Enter.into();
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(enter))).await?;
    // A terminal can send another plain Enter while the selected entry is opening.
    assert!(app.route_key_chord_event(&mut tui, enter).is_none());
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    assert!(side_frame(&mut app, &mut tui, size)?.contains("No preview available"));
    assert_eq!(app.visible_sidebar_tab(), browsing);
    assert_eq!(app.sidebar().unwrap().documents.len(), tab_count);

    // A refresh can already be queued when the tab rejects the previous result.
    let refresh = app
        .sidebar_mut()
        .active_document()
        .unwrap()
        .watch
        .as_ref()
        .unwrap()
        .refresh
        .clone();
    for (contents, reason) in [
        (vec![0xff], "No preview available"),
        ("x\n".repeat(10_001).into_bytes(), "10000 lines"),
        (vec![b'x'; 1024 * 1024 + 1], "1 MiB"),
    ] {
        std::fs::write(&child, contents)?;
        refresh.send(())?;
        let rejected = next_document_event(false).await;
        let saved = docs.join("saved");
        std::fs::rename(&listed, &saved)?;
        std::fs::create_dir(&listed)?;
        std::fs::write(&child, "unrelated file")?;
        refresh.send(())?;
        let retry = next_document_event(false).await;
        Box::pin(app.handle_event(&mut tui, &mut server, rejected)).await?;
        let screen = side_frame(&mut app, &mut tui, size)?;
        assert!(screen.contains(reason), "{screen}");
        Box::pin(app.handle_event(&mut tui, &mut server, retry)).await?;
        assert!(side_frame(&mut app, &mut tui, size)?.contains("Folder changed"));
        std::fs::remove_dir_all(&listed)?;
        std::fs::rename(&saved, &listed)?;
    }
    std::fs::write(&child, "fn example() {}")?;
    refresh.send(())?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let file = side_frame(&mut app, &mut tui, size)?;
    assert!(file.contains("fn example()"), "{file}");
    // Back keeps the tab ID, but a late file result must not replace the folder.
    refresh.send(())?;
    let late_file = next_document_event(false).await;
    drop(refresh);
    std::fs::write(listed.join("0.txt"), "")?;
    let back = KeyCode::Backspace.into();
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(back))).await?;
    assert!(app.route_key_chord_event(&mut tui, back).is_none());
    assert!(side_frame(&mut app, &mut tui, size)?.contains("Opening…"));
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    Box::pin(app.handle_event(&mut tui, &mut server, late_file)).await?;
    let folder = side_frame(&mut app, &mut tui, size)?;
    assert!(
        folder.contains("· 0.txt") && folder.contains("› · a #1.rs"),
        "{folder}"
    );
    assert_eq!(app.visible_sidebar_tab(), browsing);
    click(&mut app, &mut tui, &mut server, "⌫ back").await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    assert!(side_frame(&mut app, &mut tui, size)?.contains("› ▸ examples.v1"));
    assert_eq!(app.panel_focus(), Some(PaneFocus::Sidebar));
    assert_eq!(app.visible_sidebar_tab(), browsing);
    app.close_sidebar_tab(&mut tui, &mut server, tab).await?;
    // At the linked root Backspace stops, and the configured list cancel still closes the tab.
    for key in [back, KeyCode::Esc.into(), prefix, KeyCode::Char('q').into()] {
        assert_eq!(app.visible_sidebar_tab(), browsing);
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    assert!(side_frame(&mut app, &mut tui, size)?.contains("# Notes"));

    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    let returned = side_frame(&mut app, &mut tui, size)?;
    assert!(returned.contains("Last section."), "{returned}");
    let repeat = crossterm::event::KeyEvent::new_with_kind(
        KeyCode::Esc,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    );
    assert!(app.route_key_chord_event(&mut tui, repeat).is_none());
    assert_eq!(app.sidebar().unwrap().documents.len(), 1);
    Box::pin(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )),
    ))
    .await?;
    app.open_document(&tui, &server, parent, path);
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    assert_eq!(app.sidebar().unwrap().documents.len(), 1);
    app.open_document(
        &tui,
        &server,
        parent,
        FileLink {
            path: "closed.md".into(),
            location: None,
            environment: None,
        },
    );
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    // A closed tab can cancel its read. Hold an already completed result to test late dispatch.
    let closed_document_result = next_document_event(false).await;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    Box::pin(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )),
    ))
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut server, closed_document_result)).await?;
    assert_eq!(app.sidebar().unwrap().documents.len(), 1);
    std::fs::write(
        dir.path().join("main.rs"),
        "// first\r\n// second\r\nlet value = 3;\r\n",
    )?;
    for location in [None, Some(SourceLocation::single(/*line*/ 3, Some(5)))] {
        app.open_document(
            &tui,
            &server,
            parent,
            FileLink {
                path: "./main.rs".into(),
                location,
                environment: None,
            },
        );
        Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
        if location.is_none() {
            Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await))
                .await?;
            let Some(SidebarContent::Document(id)) = app.sidebar().unwrap().visible_content()
            else {
                panic!("the source tab should be visible");
            };
            app.sidebar_mut()
                .documents
                .get_mut(&id)
                .unwrap()
                .reader()
                .unwrap()
                .0
                .begin_search();
        }
    }
    let source = side_frame(&mut app, &mut tui, Size::new(200, 15))?;
    let preview = source
        .lines()
        .filter_map(|line| line.rsplit_once('│'))
        .map(|(_, sidebar)| sidebar.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(preview, @"
    guide.md       ×   main.rs        ×                        +  ›
    1 // first
    2 // second
    3 let value = 3;
    esc clear highlight · c copy path · p show path · ↑/↓ read
    f3 find · Tab link · f8 select
    ");
    let panel = app.conversation_frame.panel_area().unwrap();
    let buffer = tui.terminal.previous_buffer();
    let target_cell = &buffer[(panel.x + 7, panel.y + 3)];
    let adjacent = &buffer[(panel.x + 8, panel.y + 3)];
    assert_eq!(target_cell.symbol(), "v");
    assert_ne!(
        target_cell
            .modifier
            .contains(ratatui::style::Modifier::REVERSED),
        adjacent
            .modifier
            .contains(ratatui::style::Modifier::REVERSED),
    );
    assert_eq!(app.sidebar().unwrap().documents.len(), 2);
    let Some(SidebarContent::Document(id)) = app.sidebar().unwrap().visible_content() else {
        panic!("the source tab should be visible");
    };
    let (view, cells) = app
        .sidebar_mut()
        .documents
        .get_mut(&id)
        .unwrap()
        .reader()
        .unwrap();
    assert!(view.begin_select_mode(cells));
    let range = crate::markdown_render::sidebar_file_link("./main.rs#L1-L2").unwrap();
    app.open_document(&tui, &server, parent, range);
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    assert_eq!(app.sidebar().unwrap().documents.len(), 2);
    let doc = app.sidebar_mut().documents.get_mut(&id).unwrap();
    assert!(!doc.reader().unwrap().0.has_active_interaction());
    let lines = |doc: &Document| match &doc.state {
        State::Ready {
            target: Some(DocumentTarget::Source(target)),
            ..
        } => target.first_line..=target.last_line,
        _ => panic!("expected highlighted source"),
    };
    assert_eq!(lines(doc), 1..=2);
    doc.loaded(Ok(DocumentContent::Text("shorter".into())));
    assert_eq!(lines(doc), 1..=1);
    let (view, cells) = doc.reader().unwrap();
    assert!(view.begin_select_mode(cells));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    let State::Ready { view, target, .. } = &app.sidebar().unwrap().documents[&id].state else {
        panic!("the source tab should be ready");
    };
    assert!(!view.is_select_mode());
    assert!(target.is_some());
    assert!(!view.has_active_interaction());
    for remaining in [2, 1] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
            .await?;
        assert_eq!(app.sidebar().unwrap().documents.len(), remaining);
        if remaining == 2 {
            let doc = app.sidebar_mut().documents.get_mut(&id).unwrap();
            doc.loaded(Ok(DocumentContent::Text(String::new())));
            doc.loaded(Err(eyre!("temporary read failure")));
            doc.loaded(Ok(DocumentContent::Text("changed again\nsecond".into())));
            assert!(matches!(&doc.state, State::Ready { target: None, .. }));
        }
    }
    app.chat_widget
        .set_pet_image_support_for_tests(crate::pets::PetImageSupport::Unsupported(
            crate::pets::PetImageUnsupportedReason::Terminal,
        ));
    image::RgbImage::new(24, 16).save(dir.path().join("figure.png"))?;
    app.open_document(
        &tui,
        &server,
        parent,
        FileLink {
            path: "figure.png".into(),
            location: None,
            environment: None,
        },
    );
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let image = side_frame(&mut app, &mut tui, Size::new(160, 15))?;
    let image_rows = image
        .lines()
        .map(|row| row.rsplit('│').next().unwrap_or(row).trim())
        .filter(|row| {
            row.contains("PNG ·")
                || row.contains("Image preview unavailable")
                || row.contains("←/→ tabs")
                || row.contains("c copy path")
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(image_rows, @"
    PNG · 24 × 16
    Image preview unavailable in this terminal
    esc close · c copy path · p show path · ←/→ tabs
    ");
    // The same action and file identity must back the image button and footer.
    let doc = app.sidebar_mut().active_document().unwrap();
    let file = crate::sidebar_file::LocalFile::inspect(&doc.path)
        .await
        .expect("local image");
    doc.path_actions.set_local_file(Some(file));
    let _ = side_frame(&mut app, &mut tui, Size::new(160, 20))?;
    let doc = app.focused_document().unwrap();
    for ch in ['o', 'f'] {
        let action = doc
            .path_actions
            .desktop_key(KeyCode::Char(ch).into(), &app.keymap)
            .unwrap();
        let areas: Vec<_> = doc
            .path_actions
            .targets
            .iter()
            .filter_map(|(target, rect)| (*target == action).then_some(*rect))
            .collect();
        assert_eq!(areas.len(), 2);
        assert_eq!(areas[1].width, 21);
        assert!(areas[1].bottom() < areas[0].y);
    }
    app.sidebar_mut()
        .active_document()
        .unwrap()
        .path_actions
        .set_local_file(/*file*/ None);
    assert_eq!(app.sidebar().unwrap().documents.len(), 2);
    app.open_document(
        &tui,
        &server,
        parent,
        FileLink {
            path: "notes.md".into(),
            location: None,
            environment: None,
        },
    );
    app.overlay = Some(crate::pager_overlay::Overlay::Transcript(
        crate::pager_overlay::TranscriptOverlay::new(Vec::new(), app.keymap.pager.clone()),
    ));
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    assert_eq!(app.sidebar().unwrap().documents.len(), 3);
    assert!(app.overlay.take().is_some());
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let after_overlay = side_frame(&mut app, &mut tui, size)?;
    assert!(after_overlay.contains("PNG · 24 × 16"), "{after_overlay}");
    std::fs::write(
        dir.path().join("pointer.png"),
        "version https://git-lfs.github.com/spec/v1
size 123
",
    )?;
    app.open_document(
        &tui,
        &server,
        parent,
        FileLink {
            path: "pointer.png".into(),
            location: None,
            environment: None,
        },
    );
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let pointer = side_frame(&mut app, &mut tui, Size::new(200, 15))?;
    insta::assert_snapshot!(pointer.lines().filter_map(|row| row.split_once('│')).map(|(_, row)| row.trim()).filter_map(|row| row.split_once(' ').map(|(_, line)| line.trim())).filter(|row| row.starts_with("version ") || row.starts_with("size ")).collect::<Vec<_>>().join("
"), @"
    version https://git-lfs.github.com/spec/v1
    size 123
    ");
    let Some(SidebarContent::Document(pointer_id)) = app.sidebar().unwrap().visible_content()
    else {
        panic!("the pointer preview should be visible");
    };
    app.sidebar_mut().remove_document(pointer_id);

    let child = ThreadId::new();
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    assert!(app.transcript_view.document_links);
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.install_thread_widget(
        child,
        init,
        /*session*/ None,
        app.task_root,
        /*retain_previous*/ true,
    );
    assert!(
        !app.view_for_thread(parent)
            .unwrap()
            .transcript_view
            .document_links
    );
    app.select_loaded_view(app.thread_view_key(parent));
    for directory in ["featureA", "featureB"] {
        std::fs::create_dir_all(dir.path().join(directory).join("shared"))?;
        std::fs::write(
            dir.path().join(directory).join("shared/guide.md"),
            "# Guide",
        )?;
        app.open_document(
            &tui,
            &server,
            parent,
            FileLink {
                path: format!("{directory}/shared/guide.md"),
                location: None,
                environment: None,
            },
        );
        Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
        Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    }
    let _ = side_frame(&mut app, &mut tui, Size::new(76, 12))?;
    let strip = app
        .conversation_frame
        .sidebar_tab_strip()
        .expect("tab strip");
    let buffer = tui.terminal.previous_buffer();
    let labels = (strip.x..strip.right())
        .map(|x| buffer[(x, strip.y)].symbol())
        .collect::<String>();
    let duplicate_labels = labels
        .split('×')
        .map(|label| label.trim_start_matches('‹').trim())
        .filter(|label| label.starts_with("featureA/") || label.starts_with("featureB/"))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(duplicate_labels, @"
    featureA/guide.md
    featureB/guide.md
    ");
    side_frame(&mut app, &mut tui, Size::new(/*width*/ 33, /*height*/ 12))?;
    let strip = app
        .conversation_frame
        .sidebar_tab_strip()
        .expect("tab strip");
    let narrow_labels = visible_sidebar_row(&tui, strip, strip.y);
    insta::assert_snapshot!(narrow_labels, @"‹  fe…eB/g…md ×            +  ›");
    let long_file = "Before the fold.\n\n".repeat(24);
    for directory in ["feature-alpha-build", "feature-beta-build"] {
        std::fs::create_dir_all(dir.path().join(directory))?;
        std::fs::write(
            dir.path().join(directory).join("guide.md"),
            format!("{long_file}Original ending."),
        )?;
        app.open_document(
            &tui,
            &server,
            parent,
            FileLink {
                path: format!("{directory}/guide.md"),
                location: None,
                environment: None,
            },
        );
        Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
        Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    }
    side_frame(&mut app, &mut tui, Size::new(/*width*/ 33, /*height*/ 12))?;
    let strip = app
        .conversation_frame
        .sidebar_tab_strip()
        .expect("tab strip");
    let narrow_labels = visible_sidebar_row(&tui, strip, strip.y);
    insta::assert_snapshot!(narrow_labels, @"‹  2:f…ld/g…d ×            +  ›");
    // Replace the file like an editor doing an atomic save. The new last line should
    // appear in the still-open tab without reopening the file or jumping to the top.
    app.sidebar_mut()
        .active_document()
        .unwrap()
        .reader()
        .unwrap()
        .0
        .jump_to_latest();
    assert!(side_frame(&mut app, &mut tui, size)?.contains("Original ending."));
    // A stale folder link must leave the file tab, scroll position and watch intact.
    let live = app.visible_sidebar_tab().unwrap();
    let live_request = app
        .focused_document()
        .unwrap()
        .watch
        .as_ref()
        .unwrap()
        .request;
    let stale =
        crate::markdown_render::sidebar_file_link("./feature-beta-build/guide.md/").unwrap();
    app.open_document(&tui, &server, parent, stale);
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(false).await)).await?;
    let stale = app.visible_sidebar_tab().unwrap();
    assert_ne!(stale, live);
    app.close_sidebar_tab(&mut tui, &mut server, stale).await?;
    assert_eq!(app.visible_sidebar_tab(), Some(live));
    assert_eq!(
        app.focused_document()
            .unwrap()
            .watch
            .as_ref()
            .unwrap()
            .request,
        live_request
    );
    assert!(side_frame(&mut app, &mut tui, size)?.contains("Original ending."));
    // If resolution itself fails, there is no new tab in which to show the path.
    let tab_count = app.sidebar().unwrap().documents.len();
    app.open_document(
        &tui,
        &server,
        parent,
        FileLink {
            path: "~/notes.md".into(),
            location: None,
            environment: None,
        },
    );
    Box::pin(app.handle_event(&mut tui, &mut server, next_document_event(true).await)).await?;
    assert_eq!(app.sidebar().unwrap().documents.len(), tab_count);
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event, AppEvent::InsertHistoryCell(cell) if cell.display_lines(/*width*/ 120).iter()
            .any(|line| line.to_string().contains("Could not open ~/notes.md:")))
    }));

    let mut wait_for_preview = preview_waiter(&mut events, size);
    let directory = dir.path().join("feature-beta-build");
    let saved = tempfile::NamedTempFile::new_in(dir.path())?;
    std::fs::write(saved.path(), format!("{long_file}Updated ending."))?;
    saved.persist(directory.join("guide.md"))?;
    wait_for_preview(&mut app, &mut tui, &mut server, "Updated ending.").await?;

    // Moving the whole folder makes the file unreadable; bringing it back must
    // restore the scrolled reader, even after the intervening error frame.
    let moved = dir.path().join("moved");
    std::fs::rename(&directory, &moved)?;
    wait_for_preview(&mut app, &mut tui, &mut server, "File not found").await?;
    std::fs::rename(moved, directory)?;
    wait_for_preview(&mut app, &mut tui, &mut server, "Updated ending.").await?;
    let sidebar = app.conversation_frame.panel_area().expect("document panel");
    let visible = (sidebar.y..sidebar.bottom())
        .map(|row| visible_sidebar_row(&tui, sidebar, row))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("refreshed_sidebar_at_reading_position", visible);
    let document = app.sidebar().unwrap().visible_content();
    for target in [
        sidebar_input::SidebarTarget::Tab(crate::sidebar_tab_strip::TabTarget::Hide),
        sidebar_input::SidebarTarget::Restore,
    ] {
        let area = app
            .conversation_frame
            .sidebar_targets
            .iter()
            .find_map(|(candidate, area)| (*candidate == target).then_some(*area))
            .expect("painted sidebar control");
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let event = MouseEvent {
                kind,
                column: area.x + 1,
                row: area.y,
                modifiers: KeyModifiers::NONE,
            };
            Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(event))).await?;
        }
        side_frame(&mut app, &mut tui, size)?;
        if target == sidebar_input::SidebarTarget::Tab(crate::sidebar_tab_strip::TabTarget::Hide) {
            app.chat_widget.apply_external_edit("/m".into());
            side_frame(&mut app, &mut tui, size)?;
            assert!(!app.chat_widget.no_modal_or_popup_active());
            assert!(
                !app.conversation_frame
                    .sidebar_targets
                    .iter()
                    .any(|(target, _)| *target == sidebar_input::SidebarTarget::Restore)
            );
            app.chat_widget.apply_external_edit(String::new());
            side_frame(&mut app, &mut tui, size)?;
        }
    }
    assert!(app.sidebar().unwrap().visible_content() == document);

    // Repeat the pointer round trip with the default workspace shortcut.
    app.local_settings.tui.keymap = Default::default();
    enable_side_retention(&mut app)?;
    let leader = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let toggle = KeyEvent::from(KeyCode::Char('s'));
    for key in [leader, toggle, leader] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    tokio::time::pause();
    tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
    side_frame(&mut app, &mut tui, Size::new(size.width, /*height*/ 30))?;
    let hud = tui.shortcut_hud_area.expect("workspace shortcuts");
    let guide = (hud.y..hud.bottom())
        .map(|row| visible_sidebar_row(&tui, hud, row))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("restore_hidden_sidebar_guide", guide);
    tokio::time::resume();
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(toggle))).await?;
    assert!(app.sidebar().unwrap().visible_content() == document);
    assert!(side_frame(&mut app, &mut tui, size)?.contains("Updated ending."));
    // A watch refresh can replace the reader between two characters of a Find query.
    let pane = app.sidebar_mut();
    pane.show(document.unwrap(), PaneFocus::Sidebar);
    let doc = pane.active_document().unwrap();
    let file = crate::sidebar_file::LocalFile::inspect(&doc.path)
        .await
        .expect("local guide");
    doc.reader().unwrap().0.begin_search();
    assert!(side_frame(&mut app, &mut tui, size)?.contains("Find:"));
    let doc = app.sidebar_mut().active_document().unwrap();
    doc.path_actions.set_local_file(Some(file));
    doc.loaded(Ok(DocumentContent::Text("New contents".into())));
    let shortcuts = |app: &App| {
        ['o', 'f'].map(|ch| {
            app.focused_document()
                .unwrap()
                .path_actions
                .desktop_key(KeyCode::Char(ch).into(), &app.keymap)
                .is_some()
        })
    };
    assert_eq!(shortcuts(&app), [false, false]);
    let refreshed = side_frame(&mut app, &mut tui, size)?;
    assert!(refreshed.contains("New contents"), "{refreshed}");
    assert_eq!(shortcuts(&app), [true, true]);

    // Clicking the current tab's footer supersedes unresolved navigation.
    app.sidebar_mut().focus_document_request = Some(uuid::Uuid::new_v4());
    let press = link_press(&refreshed, "show path");
    let release = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        ..press
    };
    for mouse in [press, release] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(mouse))).await?;
    }
    assert_eq!(app.sidebar().unwrap().focus_document_request, None);
    assert_eq!(app.focused_document().unwrap().path_actions.scroll, Some(0));
    let doc = app.sidebar_mut().active_document().unwrap();
    doc.path_actions.dismiss();

    // Even when the error uses every row, a failed or timed-out request cannot block Finder.
    doc.loaded(Err(eyre!("{}", "long path ".repeat(100))));
    let (tx, rx) = oneshot::channel();
    doc.path_actions.desktop = desktop_request::DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    tx.send(Err("No supported app. Use Finder.")).unwrap();
    let failed = side_frame(&mut app, &mut tui, size)?;
    assert!(!failed.contains("copy path"), "{failed}");
    assert_eq!(shortcuts(&app), [true, true]);
    let (tx, rx) = oneshot::channel();
    app.sidebar_mut()
        .active_document()
        .unwrap()
        .path_actions
        .desktop = desktop_request::DesktopRequest::Pending {
        deadline: Instant::now(),
        result: rx,
    };
    side_frame(&mut app, &mut tui, size)?;
    assert!(tx.is_closed());
    assert_eq!(shortcuts(&app), [true, true]);

    server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn folder_retry_symlink_updates_and_matching_tabs() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let dir = tempfile::tempdir()?;
    app.config.cwd =
        codex_utils_absolute_path::AbsolutePathBuf::try_from(dir.path().canonicalize()?)?;
    app.local_settings.tui.animations = false;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let session = Box::pin(server.start_thread(&app.config)).await?.session;
    app.configure_test_session(session);
    enable_side_retention(&mut app)?;
    let size = Size::new(/*width*/ 120, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    side_frame(&mut app, &mut tui, size)?;
    let links = dir.path().join("links");
    std::fs::create_dir(&links)?;
    let target = dir.path().join("target.txt");
    let alias = links.join("alias.txt");
    std::fs::write(&target, "first version")?;
    std::os::unix::fs::symlink(&target, &alias)?;
    let permits = server
        .folder_reads
        .clone()
        .try_acquire_many_owned(server.folder_reads.available_permits() as u32)?;
    let root = app.open_preview(&mut tui, &mut server, "links/").await?;
    let busy = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(event @ AppEvent::SidebarDocumentLoaded { .. }) = events.recv().await {
                break event;
            }
        }
    })
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut server, busy)).await?;
    let doc = app.sidebar_mut().active_document().unwrap();
    let State::Failed { error, .. } = &doc.state else {
        panic!("expected a busy folder")
    };
    assert_eq!(error.to_string(), "Previews busy. Try again.");
    let mut wait_for_preview = preview_waiter(&mut events, size);
    // A timed-out directory worker can still hold its cancellation receiver.
    let pending = doc.watch.as_ref().unwrap().refresh.subscribe();
    drop(permits);
    app.sidebar_mut()
        .show(SidebarContent::Chooser, PaneFocus::Sidebar);
    app.activate_sidebar_tab(&mut tui, &mut server, root)
        .await?;
    wait_for_preview(&mut app, &mut tui, &mut server, "· alias.txt").await?;
    assert!(pending.has_changed().is_err());

    // Escape cancels a pending desktop request before the list can close the tab.
    let (sender, result) = oneshot::channel();
    let doc = app.sidebar_mut().active_document().unwrap();
    doc.path_actions.desktop = desktop_request::DesktopRequest::Pending {
        deadline: Instant::now() + std::time::Duration::from_secs(10),
        result,
    };
    let (confirmation, mut accepted) = oneshot::channel();
    sender
        .send(Ok(Some(crate::sidebar_file::ChooserAck {
            accepted: confirmation,
            status: Default::default(),
        })))
        .unwrap();
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert_eq!(
        accepted.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert_eq!(app.visible_sidebar_tab(), Some(root));

    // Watch the target's parent across writes through both names and atomic saves.
    app.handle_file_action(&mut tui, &server, FileAction::OpenEntry(/*index*/ 0));
    wait_for_preview(&mut app, &mut tui, &mut server, "first version").await?;
    std::fs::write(&target, "target edit")?;
    wait_for_preview(&mut app, &mut tui, &mut server, "target edit").await?;
    std::fs::write(&alias, "alias edit")?;
    wait_for_preview(&mut app, &mut tui, &mut server, "alias edit").await?;
    let saved = tempfile::NamedTempFile::new_in(dir.path())?;
    std::fs::write(saved.path(), "atomic save")?;
    saved.persist(&target)?;
    wait_for_preview(&mut app, &mut tui, &mut server, "atomic save").await?;
    let direct = app
        .open_preview(&mut tui, &mut server, "links/alias.txt")
        .await?;
    assert_ne!(direct, root);
    wait_for_preview(&mut app, &mut tui, &mut server, "atomic save").await?;
    std::fs::write(&target, "direct update")?;
    wait_for_preview(&mut app, &mut tui, &mut server, "direct update").await?;

    // With two matching roots, prefer the visible one, then the first in the strip.
    let second = app.open_preview(&mut tui, &mut server, "links/").await?;
    assert_ne!(root, second);
    wait_for_preview(&mut app, &mut tui, &mut server, "· alias.txt").await?;
    app.activate_sidebar_tab(&mut tui, &mut server, root)
        .await?;
    app.handle_file_action(&mut tui, &server, FileAction::Back);
    wait_for_preview(&mut app, &mut tui, &mut server, "· alias.txt").await?;
    app.activate_sidebar_tab(&mut tui, &mut server, second)
        .await?;
    wait_for_preview(&mut app, &mut tui, &mut server, "· alias.txt").await?;
    assert_eq!(
        app.open_preview(&mut tui, &mut server, "links/").await?,
        second
    );
    app.activate_sidebar_tab(&mut tui, &mut server, direct)
        .await?;
    assert_eq!(
        app.open_preview(&mut tui, &mut server, "links/").await?,
        root
    );
    server.shutdown().await?;
    Ok(())
}

fn preview_waiter(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    size: Size,
) -> impl AsyncFnMut(&mut App, &mut tui::Tui, &mut AppServerSession, &str) -> Result<()> + '_ {
    async move |app: &mut App, tui: &mut tui::Tui, server: &mut AppServerSession, text: &str| {
        let mut screen = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    Some(event) = server.next_event() => {
                        Box::pin(app.handle_app_server_event(server, event.event)).await;
                    }
                    Some(event @ AppEvent::SidebarDocumentLoaded { .. }) = events.recv() => {
                        Box::pin(app.handle_event(tui, server, event)).await?;
                        screen = side_frame(app, tui, size)?;
                        if screen.contains(text) {
                            return Ok::<_, color_eyre::Report>(());
                        }
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("open preview did not show {text:?}: {screen}"))
    }
}

fn visible_sidebar_row(tui: &crate::tui::Tui, sidebar: Rect, row: u16) -> String {
    let buffer = tui.terminal.previous_buffer();
    (sidebar.x..sidebar.right())
        .map(|column| buffer[(column, row)].symbol())
        .collect::<String>()
        .trim()
        .to_owned()
}

#[test]
fn closing_a_preview_waits_for_image_decoding() -> Result<()> {
    let path = PathUri::parse("file:///preview.jpg")?;
    let bytes = std::fs::read(codex_utils_cargo_bin::find_resource!(
        "tests/fixtures/progressive-squares.jpg"
    )?)?;
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(/*val*/ 1)
        .build()?
        .block_on(async {
            // Occupy the only blocking worker so the decode cannot finish before the tab closes.
            let (release, wait) = oneshot::channel::<()>();
            let worker = tokio::task::spawn_blocking(move || wait.blocking_recv());
            let (close, canceled) = oneshot::channel();
            let mut load = std::pin::pin!(load_model_document(
                std::future::ready(Ok(bytes)),
                canceled,
                &path,
                /*location*/ None,
            ));
            assert!(futures::poll!(&mut load).is_pending());
            drop(close);
            assert!(futures::poll!(&mut load).is_pending());
            release.send(()).unwrap();
            worker.await??;
            assert!(matches!(load.await?, DocumentContent::Image(_)));
            Ok(())
        })
}

#[tokio::test]
async fn binary_preview_notice_depends_on_contents() -> Result<()> {
    // Empty ZIP end-of-central-directory record with a one-byte, non-UTF-8 comment.
    let mut zip = b"PK\x05\x06".to_vec();
    zip.extend([0; 16]);
    zip.extend([1, 0, 0xff]);
    let mut previews = Vec::new();
    for (name, bytes) in [
        ("example.zip", zip.as_slice()),
        ("copy.txt", zip.as_slice()),
        ("text.zip", b"Readable text"),
        // This MP4 file-type box is valid UTF-8 but contains control characters.
        ("capture.mp4", b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom"),
    ] {
        let path = PathUri::parse(&format!("file:///archive/{name}"))?;
        let preview = match decode_document(bytes.to_vec(), &path, /*location*/ None).await {
            Ok(DocumentContent::Text(text)) => format!("{name}\n{text}"),
            Ok(DocumentContent::Image(_)) => panic!("unexpected image preview for {name}"),
            Ok(DocumentContent::Directory(..)) => panic!("unexpected folder for {name}"),
            Err(error) => {
                ratatui::text::Text::from(open_error::lines(&path, &error, /*width*/ 24))
                    .to_string()
            }
        };
        previews.push(preview);
    }
    insta::assert_snapshot!(previews.join("\n---\n"), @"
    No preview available for
    this file

    example.zip
    in /archive/
    ---
    No preview available for
    this file

    copy.txt
    in /archive/
    ---
    text.zip
    Readable text
    ---
    No preview available for
    this file

    capture.mp4
    in /archive/
    ");
    Ok(())
}

#[test]
fn preview_error_keeps_the_filename_visible_in_a_narrow_pane() -> Result<()> {
    let path = PathUri::parse("file:///archive/worktrees/docs/2026-09-11-tmux-attach-freeze.md")?;
    let message = |method: &str, reason: &str| {
        let error = codex_app_server_client::TypedRequestError::Server {
            method: method.into(),
            source: codex_app_server_protocol::JSONRPCErrorError {
                code: -32603,
                data: None,
                message: reason.into(),
            },
        };
        open_error::lines(&path, &error.into(), /*width*/ 38)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    insta::assert_snapshot!(message("fs/readFile", "No such file or directory (os error 2)"), @"
    File not found

    2026-09-11-tmux-attach-freeze.md
    in /archive/worktrees/docs/

    This file may have moved since the
    link was added.
    ");

    insta::assert_snapshot!(message("fs/readFile", "file is too large to read: limit is 999 bytes"), @"
    File too large to preview

    2026-09-11-tmux-attach-freeze.md
    in /archive/worktrees/docs/

    file is too large to read: limit is
    999 bytes
    ");
    let windows_path = PathUri::parse("file:///C:/archive/report.zip")?;
    let unavailable = crate::app_server_session::fs::PreviewUnavailable::Windows.into();
    insta::assert_snapshot!(
        ratatui::text::Text::from(open_error::lines(&windows_path, &unavailable, /*width*/ 38)),
        @r"
    Preview unavailable on Windows

    report.zip
    in C:\archive\
    "
    );
    let denied = message("fs/readFile", "Permission denied (os error 13)");
    assert_eq!(denied.lines().next(), Some("Permission denied"));
    let thread_error = message("thread/read", "No such file or directory (os error 2)");
    assert_eq!(thread_error.lines().next(), Some("Could not open file"));
    assert!(message("fs/readFile", "Storage offline").ends_with("Storage offline"));
    Ok(())
}

fn text_document(name: &str, target: PreviewTarget) -> Result<Document> {
    Ok(Document::new(
        DocumentSource::File {
            thread: ThreadId::new(),
            original_path: AppServerPath::from_app_server(name),
            cloud_root: None,
        },
        PathUri::parse(&format!("file:///{name}"))?,
        crate::backend_id::BackendId::new(),
        target,
        State::Loading(Instant::now(), /*position*/ None),
        DocumentAccess::User,
    ))
}

fn document_buffer(document: &mut Document, area: Rect) -> ratatui::buffer::Buffer {
    let State::Ready {
        view,
        cells,
        line_starts,
        target,
    } = &mut document.state
    else {
        panic!("expected a text preview");
    };
    let mut buf = ratatui::buffer::Buffer::empty(area);
    crate::terminal_palette::with_test_palette(/*colors*/ None, || {
        view.render_document(area, &mut buf, cells, line_starts, *target);
    });
    buf
}

#[test]
fn markdown_line_jumps_follow_wrapped_content_and_survive_refresh() -> Result<()> {
    let mut document = text_document("guide.md", PreviewTarget::Unknown)?;
    document.loaded(Ok(DocumentContent::Text("Earlier draft".into())));
    let source = concat!(
        "A&NewLine;B\r\n# Guide&NewLine;&NewLine;Overview\r\n",
        "A long **paragraph** wrapping across multiple rows in this document.\r\n",
        "Second *line*.\r\n\r\n",
        "### **Details**\r\n\r\n",
        "```rust\r\nlet a = 1;\r\nlet b = 2;\r\n```\r\n",
        "### **Details**\r\n\r\nLast section.\r\n\r\n",
        "| | |\r\n| --- | --- |\r\n| Oslo | OS |\r\n| | |\r\n| Lima | LI |\r\n\r\n",
        "```\r\nalpha\r\nbeta\r\ngamma\r\n```\r\n",
        "\r\n| Route | Day | Mile | Start | End | Team | Weather |\r\n",
        "| --- | --- | --- | --- | --- | --- | --- |\r\n",
        "| Riverside | Monday | 10 | 08:00 | 12:00 | North | Sunny |\r\n",
    );
    for (line, expected) in [
        (12, "### Details"),
        (2, "# Guide"),
        (3, "A long paragraph"),
        (4, "Second line."),
        (10, "let b = 2;"),
        (16, ""),
        (17, "━"),
        (19, ""),
        (20, "Lima"),
        (22, "alpha"),
        (23, "alpha"),
        (25, "gamma"),
        (28, "Route"),
        (usize::MAX, "Riverside"),
    ] {
        document.go_to(PreviewTarget::File(Some(SourceLocation::single(
            line, /*column*/ None,
        ))));
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 38, /*height*/ 5,
        );
        // Neither an empty file nor a non-empty revision with no displayed
        // rows should consume the requested jump before the rewrite finishes.
        if line == 12 {
            for revision in ["", "  \n", "[guide]: ./guide.md\n"] {
                document.loaded(Ok(DocumentContent::Text(revision.into())));
                let (view, cells) = document.reader().unwrap();
                assert!(!view.begin_select_mode(cells));
                assert!(
                    buffer_text(&document_buffer(&mut document, area))
                        .trim()
                        .is_empty()
                );
            }
            document.loaded(Ok(DocumentContent::Text(source.into())));
        }
        let buffer = document_buffer(&mut document, area);
        let text = buffer_text(&buffer);
        let rows = text.lines().collect::<Vec<_>>();
        let middle = usize::from(area.height / 2);
        if expected.is_empty() {
            assert_eq!(rows[middle], "");
            assert!(
                rows[4].contains(if line == 16 { "Oslo" } else { "Lima" }),
                "{text}"
            );
        } else {
            assert!(rows[middle].contains(expected), "line {line}: {text}");
        }
        let background = |row| buffer[(area.right() - 1, row)].bg;
        assert_ne!(background(area.height / 2), background(0), "{text}");
        if line == 16 || line == 17 {
            assert_eq!(background(1), background(0));
            assert_eq!(background(3), background(0));
        }
        if line == 2 {
            assert_eq!(&rows[middle..], &["# Guide", "", "Overview"]);
            assert_eq!(background(2), background(3));
            assert_eq!(background(2), background(4));
        }
        if line == 3 {
            assert_eq!(background(2), background(3));
            assert_eq!(background(0), background(4));
        }
        if line == 12 {
            assert_eq!(rows[middle + 2].trim(), "Last section.");
        }
        if line == 28 {
            assert!(rows[middle].contains("Riverside"), "{text}");
            assert_eq!(background(0), background(3));
        }
        if line == usize::MAX {
            assert!(rows[middle + 1].contains("Monday"), "{text}");
            assert_eq!(background(2), background(3));
            // Reflow this record into separate label and value rows.
            let narrow = Rect { width: 18, ..area };
            document.go_to(PreviewTarget::File(Some(SourceLocation::single(
                line, /*column*/ None,
            ))));
            let stacked = document_buffer(&mut document, narrow);
            assert!(buffer_text(&stacked).contains("Monday"));
            assert_eq!(stacked[(17, 2)].bg, stacked[(17, 4)].bg);
        }
    }
    Ok(())
}

#[test]
fn markdown_jump_reflows_a_table_after_leaving_select_mode() -> Result<()> {
    let mut document = text_document("guide.md", PreviewTarget::Unknown)?;
    let source = concat!(
        "| Route | Day | Mile | Start | End | Team | Weather |\n",
        "| --- | --- | --- | --- | --- | --- | --- |\n",
        "| Riverside | Monday | 10 | 08:00 | 12:00 | North | Sunny |\n",
        "\n# Arrival\n\nNext stop.\n",
    );
    document.loaded(Ok(DocumentContent::Text(source.into())));
    let narrow = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 38, /*height*/ 5,
    );
    let _ = document_buffer(&mut document, narrow);
    let (view, cells) = document.reader().unwrap();
    assert!(view.begin_select_mode(cells));
    view.end_select_mode();

    let wide = Rect {
        width: 100,
        ..narrow
    };
    let _ = document_buffer(&mut document, wide);
    document.go_to(PreviewTarget::File(Some(SourceLocation::single(
        /*line*/ 5, /*column*/ None,
    ))));
    let text = buffer_text(&document_buffer(&mut document, wide));
    assert_eq!(text.lines().nth(2), Some("# Arrival"), "{text}");
    Ok(())
}

#[test]
fn markdown_jumps_follow_verbatim_mermaid_and_math_lines() -> Result<()> {
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 38, /*height*/ 3,
    );
    let mermaid = "```mermaid\nflowchart TD\nP --> Q\nA[(Database)]\n```\n\nEnd";
    for (source, line, expected) in [
        (mermaid, 2, "flowchart TD"),
        (mermaid, 4, "A[(Database)]"),
        ("$$\r\nx\r\ny\r\n# Details\r\nEnd", 4, "# Details"),
    ] {
        let location = SourceLocation::single(line, /*column*/ None);
        let mut document = text_document("guide.md", PreviewTarget::File(Some(location)))?;
        document.loaded(Ok(DocumentContent::Text(source.into())));
        let buffer = document_buffer(&mut document, area);
        let text = buffer_text(&buffer);
        assert_eq!(text.lines().nth(1).map(str::trim), Some(expected), "{text}");
        assert_ne!(buffer[(37, 1)].bg, buffer[(37, 0)].bg);
        assert_eq!(buffer[(37, 2)].bg, buffer[(37, 0)].bg);
    }
    Ok(())
}

#[test]
fn markdown_jump_preserves_blank_html_lines_and_standalone_list_markers() -> Result<()> {
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 20, /*height*/ 3,
    );
    let location = SourceLocation::single(/*line*/ 3, /*column*/ None);
    for source in [
        "<pre>\nalpha\n\nbeta\n</pre>",
        "Intro\n\n-\n  - child\n\nEnd",
    ] {
        let mut document = text_document("guide.md", PreviewTarget::File(Some(location)))?;
        document.loaded(Ok(DocumentContent::Text(source.into())));
        let buffer = document_buffer(&mut document, area);
        let text = buffer_text(&buffer);
        if source.starts_with("<pre>") {
            assert_eq!(text, "alpha\n\nbeta");
        } else {
            let rows = text.lines().collect::<Vec<_>>();
            assert!(matches!(rows[1].trim(), "•" | "-"), "{text}");
            assert!(rows[2].contains("child"), "{text}");
        }
        assert_ne!(buffer[(19, 1)].bg, buffer[(19, 0)].bg);
        assert_eq!(buffer[(19, 2)].bg, buffer[(19, 0)].bg);
    }
    Ok(())
}

#[test]
fn source_line_jumps_center_the_wrapped_row_once() -> Result<()> {
    let link = |dest| {
        crate::markdown_render::sidebar_file_link(dest)
            .unwrap()
            .target()
    };
    let mut document = text_document("example.txt", link("example.txt:6:12"))?;
    document.loaded(Ok(DocumentContent::Text(
        "one\ntwo\nthree\nfour\nfive\n0123456789target\nseven\neight\nnine\nten".into(),
    )));
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 10, /*height*/ 5,
    );
    // Relative input cannot move an unmeasured viewport.
    let keymap = RuntimeKeymap::defaults();
    let (view, cells) = document.reader().unwrap();
    assert!(view.navigate_pager(KeyCode::Down.into(), cells, &keymap.pager));
    assert_eq!(
        buffer_text(&document_buffer(&mut document, area)),
        "five\n0123456789\ntarget\nseven\neight"
    );
    let (view, cells) = document.reader().unwrap();
    view.scroll(cells, /*rows*/ 1);
    assert_eq!(
        buffer_text(&document_buffer(&mut document, area)),
        "0123456789\ntarget\nseven\neight\nnine"
    );

    for (dest, expected) in [
        ("example.txt:6", "four\nfive\n0123456789\ntarget\nseven"),
        (
            "example.txt#L6-L6",
            "five\n0123456789\ntarget\nseven\neight",
        ),
        ("example.txt#L5-L6", "four\nfive\n0123456789\ntarget\nseven"),
        (
            "example.txt#L6C2-L6C14",
            "five\n0123456789\ntarget\nseven\neight",
        ),
        (
            "example.txt#L4C1-L6C2",
            "three\nfour\nfive\n0123456789\ntarget",
        ),
        ("example.txt:1", "one\ntwo\nthree\nfour\nfive"),
        ("example.txt:10", "target\nseven\neight\nnine\nten"),
    ] {
        document.go_to(link(dest));
        assert_eq!(
            buffer_text(&document_buffer(&mut document, area)),
            expected,
            "{dest}"
        );
    }
    // An input event can arrive between a live-tab jump and the next draw.
    document.go_to(link("example.txt:6:12"));
    document.reader().unwrap().0.begin_search();
    let _ = document_buffer(&mut document, area);
    let (view, cells) = document.reader().unwrap();
    view.scroll(cells, /*rows*/ 1);
    assert_eq!(
        buffer_text(&document_buffer(&mut document, area)),
        "0123456789\ntarget\nseven\neight\nnine"
    );
    document.reader().unwrap().0.cancel_search();
    assert_eq!(
        buffer_text(&document_buffer(&mut document, area)),
        "five\n0123456789\ntarget\nseven\neight"
    );
    for (key, expected) in [
        (KeyCode::Home, "one\ntwo\nthree\nfour\nfive"),
        (KeyCode::End, "target\nseven\neight\nnine\nten"),
        (KeyCode::Down, "0123456789\ntarget\nseven\neight\nnine"),
        (KeyCode::Up, "four\nfive\n0123456789\ntarget\nseven"),
    ] {
        document.go_to(link("example.txt:6:12"));
        let (view, cells) = document.reader().unwrap();
        assert!(view.navigate_pager(key.into(), cells, &keymap.pager));
        assert_eq!(buffer_text(&document_buffer(&mut document, area)), expected);
    }
    Ok(())
}

#[test]
fn file_ranges_clamp_to_source_and_keep_grapheme_offsets() {
    let source = "abc\r\ne\u{301}x\r\nlast";
    for (dest, expected) in [
        ("f.rs:2:2-99:8", (2..=3, 4, usize::MAX, true)),
        ("f.rs#L99-L101", (3..=3, 9, usize::MAX, false)),
        ("f.rs#L1C2-L2C2", (1..=2, 1, 4, true)),
    ] {
        let location = crate::markdown_render::sidebar_file_link(dest)
            .unwrap()
            .location
            .unwrap();
        let target = source_target(source, &[0, 4, 9], location).unwrap();
        let lines = target.first_line..=target.last_line;
        assert_eq!(
            (lines, target.offset, target.last_offset, target.mark_column),
            expected
        );
        assert_eq!(source_target("", &[], location), None);
    }
}

fn range_buffers(width: u16, bg: Option<(u8, u8, u8)>) -> [ratatui::buffer::Buffer; 2] {
    use crate::terminal_palette::DefaultColors;
    let cells: [Arc<dyn HistoryCell>; 1] = [Arc::new(FileCell {
        source: "before\nlet answer = 42;\n\nlast\nafter".into(),
        language: Some("rs".into()),
    })];
    let target = DocumentTarget::Source(SourceTarget {
        first_line: 2,
        last_line: 4,
        offset: 7,
        last_offset: 29,
        mark_column: false,
    });
    let area = Rect::new(/*x*/ 0, /*y*/ 0, width, /*height*/ 8);
    let starts = [0, 7, 24, 25, 30];
    let colors = bg.map(|bg| DefaultColors { fg: None, bg });
    crate::terminal_palette::with_test_palette(colors, || {
        [None, Some(target)].map(|location| {
            let mut buf = ratatui::buffer::Buffer::empty(area);
            TranscriptView::default().render_document(area, &mut buf, &cells, &starts, location);
            buf
        })
    })
}

#[test]
fn file_ranges_highlight_wrapped_rows_and_blank_lines() {
    let frames = [10, 52].map(|width| {
        let [plain, painted] = range_buffers(width, /*bg*/ None);
        let mut frame = vec![format!("width {width}")];
        for y in 0..painted.area.height {
            let text: String = (0..width).map(|x| painted[(x, y)].symbol()).collect();
            let tinted = painted[(width - 1, y)].bg != plain[(width - 1, y)].bg;
            if tinted || !text.trim().is_empty() {
                let mark = if tinted { "+" } else { "." };
                frame.push(format!("{mark} {text}").trim_end().to_owned());
            }
        }
        frame.join("\n")
    });
    insta::assert_snapshot!(frames.join("\n\n"));
}

#[test]
fn file_ranges_keep_syntax_foregrounds_on_light_dark_and_unknown_backgrounds() {
    use ratatui::style::Color;
    for bg in [Some((20, 20, 20)), Some((246, 246, 246)), None] {
        let [plain, painted] = range_buffers(/*width*/ 32, bg);
        let tint = painted[(0, 1)].bg;
        assert_ne!(tint, plain[(0, 1)].bg);
        for x in 0..painted.area.width {
            let cell = &painted[(x, 1)];
            let fg = plain[(x, 1)].fg;
            if fg == Color::Reset && bg.is_none() {
                assert_ne!(cell.fg, Color::Reset);
            } else {
                assert_eq!(cell.fg, fg);
            }
            assert!(!cell.modifier.contains(Modifier::REVERSED));
            assert_eq!(cell.bg, tint);
            assert_eq!(painted[(x, 0)], plain[(x, 0)]);
        }
    }
}
