#![cfg(test)]

use super::key_chords::press;
use super::*;
use crate::app::sidebar::PaneFocus;
use crate::app::sidebar::SidebarContent;
use crossterm::event::MouseEvent;
use pretty_assertions::assert_eq;
use unicode_width::UnicodeWidthStr;

#[cfg(not(windows))]
struct SplitLinks {
    app: Box<App>,
    server: AppServerSession,
    tui: tui::Tui,
    events: tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    parent: ThreadId,
    child: ThreadId,
    column: u16,
    row: u16,
}

#[cfg(not(windows))]
async fn split_links(remote: Option<PaneFocus>) -> Result<SplitLinks> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.config.cwd = app.config.codex_home.join("parent");
    std::fs::create_dir(&app.config.cwd)?;
    let first = app.config.cwd.join("first.md");
    std::fs::write(&first, "# Main chat file")?;
    std::fs::write(app.config.cwd.join("second.md"), "Second file")?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut main = server.start_thread(&app.config).await?;
    if remote == Some(PaneFocus::Main) {
        main.session.windows_sandbox_host = WindowsSandboxHost::Remote;
        main.session
            .default_environment_cwd
            .as_mut()
            .unwrap()
            .is_server_local = false;
    }
    let parent = main.session.thread_id;
    let reply = ThreadItemPayload::AgentMessage {
        file_environment: None,
        id: "reply".into(),
        text: "- Earlier row\n- [First file](./first.md)\n- [Second file](./second.md)".into(),
        phase: None,
        memory_citation: None,
        moderation: None,
        delivery: None,
        questions: None,
        intelligent_ui: None,
    };
    app.enqueue_primary_thread_session(
        main.session,
        vec![test_turn("turn", TurnStatus::Completed, vec![reply])],
    )
    .await?;
    let mut side_config = app.config.clone();
    side_config.cwd = app.config.cwd.join("side");
    std::fs::create_dir(&side_config.cwd)?;
    std::fs::write(side_config.cwd.join("first.md"), "Side file")?;
    let mut side = server.start_thread(&side_config).await?;
    if remote == Some(PaneFocus::Sidebar) {
        side.session.windows_sandbox_host = WindowsSandboxHost::Remote;
        side.session
            .default_environment_cwd
            .as_mut()
            .unwrap()
            .is_server_local = false;
    }
    let child = side.session.thread_id;
    app.ensure_thread_channel(child)
        .store
        .lock()
        .await
        .set_session(side.session, side.turns);
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    let size = Size::new(/*width*/ 109, /*height*/ 12);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    enable_side_retention(&mut app)?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    // If a press switches chats, restoring the taller draft moves the second link under it.
    app.chat_widget
        .apply_external_edit("Draft one\nDraft two".into());
    app.sidebar_mut()
        .show(SidebarContent::Chat(child), PaneFocus::Main);
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    enable_side_retention(&mut app)?;
    app.local_settings.tui.animations = false;
    app.local_settings.tui.copy_on_select = codex_config::types::CopyOnSelect::Never;
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let frame = side_frame(&mut app, &mut tui, size)?;
    let (column, row) = frame
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let (before, _) = line.split_once("First file")?;
            Some((before.width() as u16, row as u16))
        })
        .unwrap_or_else(|| panic!("missing link in passive chat\n{frame}"));
    assert_eq!(
        app.conversation_frame.side_pane().unwrap().passive_thread,
        parent
    );

    Ok(SplitLinks {
        app,
        server,
        tui,
        events,
        parent,
        child,
        column,
        row,
    })
}

#[cfg(not(windows))]
#[tokio::test]
async fn clicking_a_file_in_the_other_chat_opens_the_file_under_the_pointer() -> Result<()> {
    let SplitLinks {
        mut app,
        mut events,
        mut server,
        mut tui,
        column,
        row,
        child,
        ..
    } = boxed_future!(split_links(/*remote*/ None)).await?;
    let first = app.config.codex_home.join("parent/first.md");
    std::fs::write(&first, "# Main chat file\n\n[Next](./second.md)")?;
    let size = tui.terminal.last_known_screen_size;
    app.observe_pointer(&mut tui, &mouse(MouseEventKind::Moved, column, row));
    let hover = side_frame(&mut app, &mut tui, size)?;
    let (passive, _) = hover.lines().next_back().unwrap().split_once('│').unwrap();
    insta::assert_snapshot!(passive.trim(), @"./first.md");
    let left = MouseButton::Left;
    let down = mouse(MouseEventKind::Down(left), column, row);
    let up = mouse(MouseEventKind::Up(left), column, row);
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, down)).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::FocusGained)).await?;
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, up)).await?;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("one click should open the file")
            .expect("event stream");
        let loaded = matches!(event, AppEvent::SidebarDocumentLoaded { .. });
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
        if loaded {
            break;
        }
    }
    assert_eq!(app.focused_document().unwrap().path.to_abs_path()?, first);
    let frame = side_frame(&mut app, &mut tui, size)?;
    assert!(frame.contains("Main chat file"), "{frame}");
    let view = app.sidebar().unwrap().visible_link_view().unwrap();
    let gap = usize::from(view.remaining_area().bottom());
    let (area, _) = view.visible_document_links().next().unwrap();
    app.observe_pointer(&mut tui, &mouse(MouseEventKind::Moved, area.x, area.y));
    let hover = side_frame(&mut app, &mut tui, size)?;
    let (_, preview) = hover.lines().nth(gap).unwrap().split_once('│').unwrap();
    insta::assert_snapshot!(preview.trim(), @"./second.md");
    for (before, after) in frame.lines().zip(hover.lines()).skip(gap + 1) {
        assert_eq!(before.rsplit('│').next(), after.rsplit('│').next());
    }

    // Switch chats while a second request is queued and the first is resolving.
    app.sidebar_mut()
        .show(SidebarContent::Chat(child), PaneFocus::Main);
    let link = crate::markdown_render::FileLink {
        path: "./first.md".into(),
        location: None,
        environment: None,
    };
    app.queue_document_open(&server, child, link.clone());
    let queued = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, AppEvent::OpenSidebarDocument { .. }))
        .expect("queued file click");
    app.open_document(&tui, &server, child, link);
    let resolved = loop {
        let event = events.recv().await.expect("document resolution");
        if matches!(event, AppEvent::SidebarDocumentResolved { .. }) {
            break event;
        }
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
    };
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    boxed_future!(app.handle_event(&mut tui, &mut server, resolved)).await?;
    boxed_future!(app.handle_event(&mut tui, &mut server, queued)).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(child));
    assert!(app.focused_document().is_none());
    assert!(app.sidebar().unwrap().focus_document_request.is_none());
    server.shutdown().await?;
    Ok(())
}

#[cfg(not(windows))]
#[tokio::test]
async fn passive_drag_preserves_find_and_owns_copy() -> Result<()> {
    let SplitLinks {
        mut app,
        mut server,
        mut tui,
        column,
        row,
        parent,
        ..
    } = boxed_future!(split_links(/*remote*/ None)).await?;
    app.transcript_view.begin_search();
    app.transcript_view.paste_search("Draft");
    let left = MouseButton::Left;
    for event in [
        mouse(MouseEventKind::Down(left), column, row),
        mouse(MouseEventKind::Drag(left), column + 3, row),
        mouse(MouseEventKind::Up(left), column + 3, row),
    ] {
        boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(app.transcript_view.is_search_editing());
    let peer = app.view_for_thread_mut(parent).unwrap();
    assert!(peer.transcript_view.has_selection_range());
    let size = tui.terminal.last_known_screen_size;
    let screen = side_frame(&mut app, &mut tui, size)?;
    assert!(screen.contains("Draft"), "{screen}");
    server.shutdown().await?;
    Ok(())
}

#[cfg(not(windows))]
#[tokio::test]
async fn file_labels_follow_the_source_workspace_in_both_panes() -> Result<()> {
    for remote in [PaneFocus::Main, PaneFocus::Sidebar] {
        let SplitLinks {
            mut app,
            mut server,
            mut tui,
            parent,
            mut events,
            ..
        } = boxed_future!(split_links(Some(remote))).await?;
        let size = tui.terminal.last_known_screen_size;
        for focus in [PaneFocus::Sidebar, PaneFocus::Main] {
            if focus == PaneFocus::Main {
                app.select_agent_thread(&mut tui, &mut server, parent)
                    .await?;
                drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            }
            boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
            let screen = side_frame(&mut app, &mut tui, size)?;
            assert!(screen.contains("First file"), "{screen}");
            assert_eq!(
                screen.contains("first.md"),
                remote == PaneFocus::Main,
                "{screen}"
            );
        }
        server.shutdown().await?;
    }
    Ok(())
}

#[cfg(not(windows))]
#[tokio::test]
async fn passive_file_error_belongs_to_the_source_chat() -> Result<()> {
    let SplitLinks {
        mut app,
        mut server,
        mut tui,
        parent,
        child,
        mut events,
        ..
    } = boxed_future!(split_links(/*remote*/ None)).await?;
    app.open_document(
        &tui,
        &server,
        parent,
        crate::markdown_render::FileLink {
            path: "C:/repo/guide.md".into(),
            location: None,
            environment: None,
        },
    );
    loop {
        let event = events.recv().await.expect("resolution");
        let resolved = matches!(event, AppEvent::SidebarDocumentResolved { .. });
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
        if resolved {
            break;
        }
    }
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(child));
    let size = Size::new(/*width*/ 160, /*height*/ 24);
    let frame = side_frame(&mut app, &mut tui, size)?;
    let error = frame
        .lines()
        .find(|line| line.contains("Could not open"))
        .unwrap_or_else(|| panic!("{frame}"));
    assert!(
        error.split_once('│').unwrap().0.contains("Could not open"),
        "{frame}"
    );
    server.shutdown().await?;
    Ok(())
}

async fn file_path_test_app() -> Result<(Box<App>, tui::Tui, AppServerSession)> {
    let mut app = make_test_app().await;
    let parent = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(parent, app.config.cwd.to_path_buf()),
        vec![test_turn("parent-turn", TurnStatus::Completed, Vec::new())],
    )
    .await?;
    app.thread_views
        .current_mut()
        .transcript_cells
        .push(Arc::new(crate::history_cell::AgentMarkdownCell::new(
            "[Guide](./guide.md)".into(),
            app.config.cwd.as_path(),
        )));
    enable_side_retention(&mut app)?;
    app.local_settings.tui.animations = false;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = start_config_write_test_app_server(&app).await?;
    app.refresh_sidebar_files(&server, parent).await;
    let pane = app.sidebar_mut();
    pane.show(SidebarContent::Chooser, PaneFocus::Sidebar);
    pane.choice = pane.chat_tabs().file_start();
    let path = KeyCode::Char('p').into();
    Box::pin(press(&mut app, &mut tui, &mut server, path)).await?;
    assert!(app.sidebar().unwrap().showing_file_path);
    Ok((app, tui, server))
}

#[tokio::test]
async fn sidebar_file_path_escape_requires_focus_but_mouse_back_does_not() -> Result<()> {
    let (mut app, mut tui, mut server) = file_path_test_app().await?;
    let size = Size::new(/*width*/ 140, /*height*/ 18);
    let choice = app.sidebar().unwrap().choice;
    let path = KeyCode::Char('p').into();
    let esc = KeyCode::Esc.into();
    app.focus_workspace_composer(&mut tui);
    let frame = side_frame(&mut app, &mut tui, size)?;
    fn footer(frame: &str) -> &str {
        let row = frame.lines().last().unwrap();
        row.rsplit_once('│').unwrap().1.trim()
    }
    insta::assert_snapshot!(footer(&frame), @"back · ⌃x s focus sidebar");
    Box::pin(press(&mut app, &mut tui, &mut server, esc)).await?;
    assert!(app.backtrack.primed);
    assert_eq!(app.chooser_focus(), Some(PaneFocus::Main));
    assert!(app.sidebar().unwrap().showing_file_path);

    let click_back =
        async |app: &mut App, tui: &mut tui::Tui, server: &mut AppServerSession| -> Result<()> {
            let frame = side_frame(app, tui, size)?;
            let (prefix, _) = frame.lines().last().unwrap().rsplit_once("back").unwrap();
            let left = MouseButton::Left;
            for kind in [MouseEventKind::Down(left), MouseEventKind::Up(left)] {
                let event = mouse(kind, prefix.width() as u16, size.height - 1);
                boxed_future!(app.handle_tui_event(tui, server, event)).await?;
            }
            assert!(!app.sidebar().unwrap().showing_file_path);
            assert_eq!(app.chooser_focus(), Some(PaneFocus::Sidebar));
            assert_eq!(app.sidebar().unwrap().choice, choice);
            Ok(())
        };
    click_back(&mut app, &mut tui, &mut server).await?;

    // Click below the file list to resume keyboard navigation on the selected file.
    app.focus_workspace_composer(&mut tui);
    side_frame(&mut app, &mut tui, size)?;
    let panel = app.conversation_frame.panel_area().unwrap();
    let left = MouseButton::Left;
    for kind in [MouseEventKind::Down(left), MouseEventKind::Up(left)] {
        let event = mouse(kind, panel.right() - 1, panel.bottom() - 2);
        boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(app.chooser_focus(), Some(PaneFocus::Sidebar));
    Box::pin(press(&mut app, &mut tui, &mut server, path)).await?;
    let frame = side_frame(&mut app, &mut tui, size)?;
    insta::assert_snapshot!(footer(&frame), @"esc back · ↓ scroll");
    click_back(&mut app, &mut tui, &mut server).await?;

    app.local_settings.tui.keymap = toml::from_str("[list]\ncancel = []")?;
    enable_side_retention(&mut app)?;
    Box::pin(press(&mut app, &mut tui, &mut server, path)).await?;
    let frame = side_frame(&mut app, &mut tui, size)?;
    assert_eq!(footer(&frame), "back · ↓ scroll");
    click_back(&mut app, &mut tui, &mut server).await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn sidebar_file_path_body_click_focuses_without_bypassing_pending_chord() -> Result<()> {
    let (mut app, mut tui, mut server) = file_path_test_app().await?;
    app.chat_widget.insert_str("parent draft");
    let choice = app.sidebar().unwrap().choice;
    app.focus_workspace_composer(&mut tui);
    let size = Size::new(/*width*/ 140, /*height*/ 18);
    side_frame(&mut app, &mut tui, size)?;
    let body =
        crate::sidebar_chooser::file_path_areas(app.conversation_frame.panel_area().unwrap())[0];
    let point = (body.right() - 1, body.bottom() - 1);
    for (button, modifiers) in [
        (MouseButton::Left, KeyModifiers::SHIFT),
        (MouseButton::Left, KeyModifiers::CONTROL),
        (MouseButton::Middle, KeyModifiers::NONE),
        (MouseButton::Left, KeyModifiers::NONE),
    ] {
        for kind in [MouseEventKind::Down(button), MouseEventKind::Up(button)] {
            let event = TuiEvent::Mouse(MouseEvent {
                kind,
                column: point.0,
                row: point.1,
                modifiers,
            });
            boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        }
        let focus = if button == MouseButton::Left && modifiers.is_empty() {
            PaneFocus::Sidebar
        } else {
            PaneFocus::Main
        };
        assert_eq!(app.chooser_focus(), Some(focus));
        assert_eq!(app.sidebar().unwrap().choice, choice);
        assert!(app.sidebar().unwrap().showing_file_path);
        assert_eq!(app.chat_widget.composer_text_with_pending(), "parent draft");
        side_frame(&mut app, &mut tui, size)?;
    }

    let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let esc = KeyCode::Esc.into();
    Box::pin(press(&mut app, &mut tui, &mut server, prefix)).await?;
    assert!(app.key_chord_matcher.is_pending());
    Box::pin(press(&mut app, &mut tui, &mut server, esc)).await?;
    assert!(!app.key_chord_matcher.is_pending());
    assert!(app.sidebar().unwrap().showing_file_path);
    Box::pin(press(&mut app, &mut tui, &mut server, esc)).await?;
    assert!(!app.sidebar().unwrap().showing_file_path);
    assert_eq!(app.chat_widget.composer_text_with_pending(), "parent draft");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parking_preserves_link_rows_under_the_current_preview_policy() -> Result<()> {
    use crate::ThreadParamsMode::Embedded;
    use crate::app::owned_transcript::tests::buffer_text;
    use crate::app::side_pane::SidePaneLayout;
    use crate::history_cell::AgentMarkdownCell;
    use crate::markdown_render::preferences::DocumentLinks;
    use crate::markdown_render::preferences::set_document_links;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let cwd = std::env::current_dir()?;
    let mut app = make_test_app().await;
    let app = app.as_mut();
    let pane = app.thread_views.current_mut();

    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 20, /*height*/ 16,
    );
    let layout = SidePaneLayout {
        passive: area,
        passive_thread: codex_protocol::ThreadId::new(),
        focused: Rect::default(),
        divider: area.right(),
        tab_strip: Rect::default(),
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.terminal.set_viewport_area(area);
    let mut snapshots = Vec::new();
    for reply in [
        "See [the guide](./reference.md).",
        "查看[实现说明](./docs/reference.md:21)中的引用。",
    ] {
        pane.transcript_cells = vec![Arc::new(AgentMarkdownCell::new(
            format!("{reply}\n\nWATCH THIS LINE"),
            &cwd,
        ))];
        for previews in [true, false] {
            set_document_links(DocumentLinks::for_session(Embedded, previews));
            let mut focused = Buffer::empty(area);
            pane.transcript_view
                .render(area, &mut focused, &pane.transcript_cells);
            let mut frame = tui.terminal.get_frame();
            frame.buffer.reset();
            layout.paint_companion(
                pane,
                &mut frame,
                &app.local_settings,
                &app.keymap,
                /*watch_only*/ true,
            );
            let parked = buffer_text(frame.buffer);
            assert_eq!(parked, buffer_text(&focused));
            let mut restored = Buffer::empty(area);
            pane.transcript_view
                .render(area, &mut restored, &pane.transcript_cells);
            assert_eq!(parked, buffer_text(&restored));
            assert!(parked.contains("WATCH THIS LINE"));
            if reply.is_ascii() {
                snapshots.push(parked.trim_end().to_owned());
            } else {
                assert_eq!(parked.contains("docs"), !previews);
            }
        }
    }
    insta::assert_snapshot!(snapshots.join("\n---\n"), @"
    • See the guide.

      WATCH THIS LINE
    ---
    • See the guide (./
      reference.md).

      WATCH THIS LINE
    ");
    Ok(())
}
