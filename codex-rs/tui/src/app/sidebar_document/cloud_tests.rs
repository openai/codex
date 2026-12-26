#![cfg(test)]
//! Check the source computer survives replay, streaming and sidebar activation.

use super::*;
use crate::app::owned_transcript::tests::attach_thread;
use crate::app::owned_transcript::tests::mouse;
use crate::app::test_support::enable_side_retention;
use crate::app::test_support::side_frame;
use crate::app::tests::make_test_app_with_channels;
use crate::app::tests::test_turn;
use crate::markdown_render::preferences::DocumentLinks;
use crate::markdown_render::preferences::set_document_links;
use crate::test_support::boxed_future;
use crate::thread_transcript::RawReasoningVisibility;
use crate::thread_transcript::thread_items_to_transcript_cells;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::CloudClient;
use codex_app_server_protocol::ServerNotification;
use crossterm::event::MouseButton::Left;
use pretty_assertions::assert_eq;
use ratatui::layout::Size;

#[tokio::test]
async fn live_and_saved_cloud_replies_open_the_original_computers_file() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        app.selected_backend_id(),
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    app.app_server_target = AppServerTarget::Cloud;
    app.chat_widget.thread_params_mode = crate::ThreadParamsMode::Cloud;
    let thread = ThreadId::new();
    attach_thread(&mut app, thread);
    enable_side_retention(&mut app)?;
    app.local_settings.tui.animations = false;
    app.refresh_transcript_document_links();
    let original_path = AppServerPath::from_app_server("/workspace/review guide.md");
    let fs = server.file_system();
    let missing = fs.resolve_document(thread, &original_path, /*environment*/ None);
    let error = missing.await.unwrap_err();
    assert!(error.to_string().contains("Cloud computer"));
    let item = serde_json::from_value(serde_json::json!({
        "type": "agentMessage", "id": "reply",
        "text": "[Full review guide](sandbox:/workspace/review%20guide.md#L2)",
        "fileEnvironment": { "environmentId": "vm_A", "workspaceRoots": ["/workspace"] }
    }))?;
    // A fresh thread can receive this whole reply without any preceding deltas.
    let done = serde_json::from_value(serde_json::json!({
        "threadId": thread, "turnId": "turn", "item": item, "completedAtMs": 1
    }))?;
    let chat = &mut app.chat_widget;
    chat.apply_parked_notification(ServerNotification::ItemCompleted(done));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event, AppEvent::ConsolidateAgentMessage { file_environment: Some(slot), .. }
                if slot.get().unwrap().environment_id == "vm_A"
        ))
    );
    app.transcript_cells = thread_items_to_transcript_cells(
        Some(thread),
        app.config.cwd.as_path(),
        [item],
        RawReasoningVisibility::Hidden,
        /*config*/ None,
    );
    let size = Size::new(/*width*/ 120, /*height*/ 20);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let screen = side_frame(&mut app, &mut tui, size)?;
    assert!(screen.contains("Full review guide"));
    let (area, _) = app.transcript_view.visible_document_links().next().unwrap();
    for kind in [MouseEventKind::Down(Left), MouseEventKind::Up(Left)] {
        let click = mouse(kind, area.x, area.y);
        boxed_future!(app.handle_tui_event(&mut tui, &mut server, click)).await?;
    }
    let timeout = std::time::Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout(timeout, events.recv()).await?.unwrap();
        let resolved = matches!(event, AppEvent::SidebarDocumentResolved { .. });
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
        if resolved {
            break;
        }
    }
    assert_eq!(app.panel_focus(), Some(PaneFocus::Sidebar));
    let Some(SidebarTab::Document(tab)) = app.visible_sidebar_tab() else {
        panic!("expected document reader");
    };
    let doc = app.sidebar_mut().documents.get_mut(&tab).unwrap();
    let path = PathUri::parse("file:///workspace/review%20guide.md")?;
    let root = RegisteredPath::new("vm_A".into(), PathUri::parse("file:///workspace")?);
    assert!(doc.same_file(&path, Some(&root)));
    let line = SourceLocation::single(/*line*/ 2, /*column*/ None);
    assert_eq!(doc.target, PreviewTarget::File(Some(line)));
    assert!(commands.try_recv().is_err());
    let request = doc.watch.as_ref().unwrap().request;
    app.refresh_visible_snapshot(&server);
    let doc = app.sidebar_mut().documents.get_mut(&tab).unwrap();
    assert_eq!(doc.watch.as_ref().unwrap().request, request);
    doc.loaded(Ok(DocumentContent::Text("first\n**second**".into())));
    // The first draw resolves the requested line before a refresh saves the reading position.
    let rendered = side_frame(&mut app, &mut tui, size)?;
    assert!(
        rendered.lines().any(|row| row.ends_with("second")),
        "{rendered}"
    );
    app.refresh_visible_snapshot(&server);
    let doc = app.sidebar_mut().documents.get_mut(&tab).unwrap();
    assert_ne!(doc.watch.as_ref().unwrap().request, request);
    assert!(matches!(doc.state, State::Loading(_, Some(_))));
    doc.loaded(Ok(DocumentContent::Text("fresh".into())));
    let open = |app: &mut App, computer: &str, target| {
        let file = ResolvedDocument {
            path: path.clone(),
            cloud_root: Some(RegisteredPath::new(computer.into(), root.path.clone())),
        };
        let origin = DocumentOrigin::User { focus: true };
        app.open_document_tab(&server, thread, original_path.clone(), file, target, origin)
            .unwrap()
    };
    // After scrolling to the end, a plain link keeps our place. A line link uses the new file.
    let mut visible = Vec::new();
    for (target, text) in [
        (PreviewTarget::Unknown, "Start\n\nOld ending"),
        (PreviewTarget::Unknown, "Start\n\nUpdated ending"),
        (
            PreviewTarget::File(Some(line)),
            "New heading\nLine two\nLast",
        ),
    ] {
        assert_eq!(open(&mut app, "vm_A", target), tab);
        let doc = app.sidebar_mut().documents.get_mut(&tab).unwrap();
        assert!(matches!(doc.state, State::Loading(..)));
        doc.loaded(Ok(DocumentContent::Text(text.into())));
        let State::Ready {
            view,
            cells,
            line_starts,
            target,
        } = &mut doc.state
        else {
            panic!("expected a readable document");
        };
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 32, /*height*/ 1,
        );
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        view.render_document(area, &mut buffer, cells, line_starts, *target);
        visible.push(crate::app::owned_transcript::tests::buffer_text(&buffer));
        view.jump_to_latest();
    }
    insta::assert_snapshot!(visible.join("\n"), @"
    Start
    Updated ending
    Line two
    ");
    // A different computer at the same path gets a different tab. A rejected
    // login check there must also retire the first tab's cached bytes.
    app.backend_event_generations
        .insert(server.backend_id(), uuid::Uuid::new_v4());
    let other = open(&mut app, "vm_B", PreviewTarget::Unknown);
    assert_ne!(tab, other);
    let sibling = &app.sidebar().unwrap().documents[&other];
    let pending = sibling.watch.as_ref().unwrap().request;
    // A background daemon can disconnect while one Cloud tab is loaded and another is loading.
    let replacement = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let local = replacement.backend_id();
    let lost = codex_app_server_client::AppServerEvent::Disconnected {
        message: "daemon stopped".into(),
    };
    app.disconnect_backend(local);
    app.observe_cloud_row(local, &lost);
    app.bind_test_backend(local);
    app.rotate_event_receiver(&mut events);
    let mut old = replacement.request_view();
    app.install_reconnected_session(&mut old, replacement, /*archived_thread*/ None)
        .await;
    app.bind_test_backend(server.backend_id());
    let docs = &app.sidebar().unwrap().documents;
    assert!(matches!(docs[&tab].state, State::Ready { .. }));
    assert_eq!(docs[&other].watch.as_ref().unwrap().request, pending);
    let event = tokio::time::timeout(timeout, app.saved_openings.next_event(&mut events))
        .await?
        .unwrap();
    let mut rejected = app.accept_backend_completion(event).unwrap();
    let AppEvent::SidebarDocumentLoaded {
        request, result, ..
    } = &mut rejected
    else {
        panic!("expected the pending Cloud read after reconnect");
    };
    assert_eq!(*request, pending);
    *result = Err(codex_app_server_client::CloudRecoverySignInChanged.into());
    boxed_future!(app.handle_event(&mut tui, &mut server, rejected)).await?;
    let doc = &app.sidebar().unwrap().documents[&tab];
    assert!(doc.watch.is_none() && matches!(doc.state, State::Failed { .. }));

    app.refresh_visible_snapshot(&server);
    assert!(app.sidebar().unwrap().documents[&tab].watch.is_some());
    app.disconnect_backend(server.backend_id());
    assert!(app.sidebar().unwrap().documents[&tab].watch.is_none());
    Ok(())
}

#[tokio::test]
async fn parked_links_use_the_streaming_computer_before_completion() -> Result<()> {
    use crate::ThreadParamsMode::Cloud;
    use crate::ThreadParamsMode::Embedded;
    enum Start {
        Live,
        Snapshot,
        OlderPage(Option<i64>),
    }
    for (origin, foreground, start) in [
        (Cloud, DocumentLinks::Local, Start::Live),
        (Cloud, DocumentLinks::Local, Start::Snapshot),
        (Cloud, DocumentLinks::Local, Start::OlderPage(None)),
        (Cloud, DocumentLinks::Local, Start::OlderPage(Some(1))),
        (Embedded, DocumentLinks::Cloud, Start::Live),
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let thread = ThreadId::new();
        attach_thread(&mut app, thread);
        enable_side_retention(&mut app)?;
        app.chat_widget.thread_params_mode = origin;
        set_document_links(foreground);
        let item = serde_json::from_value(serde_json::json!({
            "type":"agentMessage", "id":"a", "text":"",
            "fileEnvironment":{"environmentId":"vm_A","workspaceRoots":["/workspace"]}
        }))?;
        let chat = &mut app.chat_widget;
        let mut late_page = None;
        let target = &AppServerTarget::Cloud;
        let mut replay =
            |turns| chat.replay_backend_thread_turns(turns, ReplayKind::ThreadSnapshot, target);
        match start {
            Start::Snapshot => replay(vec![test_turn("turn", TurnStatus::InProgress, vec![item])]),
            Start::OlderPage(completed_at_ms) => {
                replay(Vec::new());
                let mut entry = codex_app_server_protocol::ThreadItem::untimed(item);
                entry.completed_at_ms = completed_at_ms;
                late_page = Some(entry);
            }
            Start::Live => {
                let start = serde_json::from_value(serde_json::json!({
                    "threadId": thread, "turnId": "turn", "item": item, "startedAtMs": 0
                }))?;
                chat.apply_parked_notification(ServerNotification::ItemStarted(start));
            }
        }
        let delta = serde_json::from_value(serde_json::json!({
            "threadId":thread, "turnId":"turn","itemId":"a","delta":"[Guide](sandbox:/workspace/guide.md)\n\n[Draft](sandbox:/workspace/draft.txt)"
        }))?;
        chat.apply_parked_notification(ServerNotification::AgentMessageDelta(delta));
        chat.on_commit_tick();
        let width = 80;
        let mut lines = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let AppEvent::InsertHistoryCell(cell) = event {
                lines.extend(cell.transcript_hyperlink_lines(width));
            }
        }
        assert!(!lines.is_empty());
        lines.extend(chat.active_cell_transcript_hyperlink_lines(width).unwrap());
        let links = lines
            .iter()
            .flat_map(|line| &line.hyperlinks)
            .filter(|link| link.is_document())
            .map(|link| link.source.file_environment.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(links.len(), if origin == Cloud { 2 } else { 0 });
        if let Some(entry) = late_page {
            assert!(links.iter().all(|link| link.get().is_none()));
            chat.remember_older_cloud_reply("turn", &entry, &TurnStatus::InProgress);
        }
        if origin == Cloud && matches!(start, Start::Live) {
            // A second reply starts while the first still has an active tail.
            let next = serde_json::from_value(serde_json::json!({
                "threadId": thread, "turnId": "turn", "startedAtMs": 1,
                "item": {
                    "id": "b", "type": "agentMessage", "text": "[Other](sandbox:/workspace/b.md)",
                    "fileEnvironment": {"environmentId": "vm_B", "workspaceRoots": ["/workspace"]}
                }
            }))?;
            chat.apply_parked_notification(ServerNotification::ItemStarted(next));
            let tail = chat.active_cell_transcript_hyperlink_lines(width).unwrap();
            let other = tail
                .iter()
                .flat_map(|line| &line.hyperlinks)
                .find(|link| link.destination == "/workspace/b.md")
                .unwrap();
            let slot = other.source.file_environment.as_deref().unwrap();
            assert_eq!(slot.get().unwrap().environment_id, "vm_B");

            // An unrelated completion without a computer must not consume B's stream.
            let done = serde_json::from_value(serde_json::json!({
                "threadId": thread, "turnId": "turn", "completedAtMs": 2,
                "item": {"id": "c", "type": "agentMessage", "text": "[No origin](sandbox:/workspace/c.md)"}
            }))?;
            chat.apply_parked_notification(ServerNotification::ItemCompleted(done));
            assert!(chat.has_active_agent_stream());
        }
        for link in links {
            assert_eq!(link.get().unwrap().environment_id, "vm_A");
        }
    }
    Ok(())
}
