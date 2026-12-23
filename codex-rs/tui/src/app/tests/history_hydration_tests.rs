//! Public history requests preserve bounded metadata loading, cursor ownership and retry settings.

use super::session_lifecycle_requests::recorded_params;
use super::session_lifecycle_requests::start_recording_app_server;
use super::*;
use crate::app_server_session::HistoryHydrationScope;
use crate::legacy_core::config::TerminalResizeReflowMaxRows;
use crate::pager_overlay::TranscriptHistoryState;
use crate::session_start::SessionStartAction;
use crate::session_start::SessionStartConfig;
use crate::session_start::SessionStartOutcome;
use crate::session_start::complete_session_start;
use crate::transcript_mode::TranscriptMode;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::rollout_path;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::user_input::UserInput as CoreUserInput;
use codex_state::SqliteConfig;
use pretty_assertions::assert_eq;
use pretty_assertions::assert_ne;

async fn history_fixture(
    item_counts: &[usize],
) -> Result<(
    Box<App>,
    tempfile::TempDir,
    SessionTarget,
    tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
)> {
    let (mut app, events, _ops) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    let filename_timestamp = "2026-01-02T00-00-00";
    let timestamp = "2026-01-02T00:00:00Z";
    let id = create_fake_paginated_rollout(
        codex_home.path(),
        filename_timestamp,
        timestamp,
        "history hydration",
        Some(app.config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .map_err(|error| color_eyre::eyre::eyre!(error))?;
    let thread_id = ThreadId::from_string(&id)?;
    let path = rollout_path(codex_home.path(), filename_timestamp, &id);
    let mut records = std::fs::read_to_string(&path)?
        .lines()
        .take(/*n*/ 1)
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    for (index, count) in item_counts.iter().enumerate() {
        let turn_id = format!("turn-{index}");
        let mut events = vec![EventMsg::TurnStarted(TurnStartedEvent {
            turn_attribution: None,
            turn_id: turn_id.clone(),
            client_turn_id: None,
            root_turn_id: None,
            trace_id: None,
            started_at: None,
            model_context_window: None,
            collaboration_mode_kind: Default::default(),
        })];
        for item in 0..*count {
            events.push(EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: turn_id.clone(),
                started_at_ms: None,
                completed_at_ms: 0,
                item: TurnItem::UserMessage(UserMessageItem {
                    id: format!("item-{index}-{item}"),
                    client_id: None,
                    content: vec![CoreUserInput::Text {
                        text: format!("prompt {index} {item}"),
                        text_elements: Vec::new(),
                    }],
                }),
            }));
        }
        events.push(EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id,
            client_turn_id: None,
            last_agent_message: None,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            time_to_first_token_ms: None,
        }));
        for event in events {
            records.push(serde_json::json!({
                "timestamp": timestamp, "ordinal": records.len(),
                "type": "event_msg", "payload": event,
            }));
        }
    }
    let contents = records
        .into_iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, format!("{contents}\n"))?;
    let target = SessionTarget {
        backend_id: crate::backend_id::BackendId::new(),
        path: Some(path),
        thread_id,
        cwd: None,
        history_mode: Some(codex_app_server_protocol::ThreadHistoryMode::Paginated),
    };
    Ok((app, codex_home, target, events))
}

#[tokio::test]
async fn history_hydration_metadata_tracks_missing_turns_and_stale_completions_keep_new_request()
-> Result<()> {
    let (mut app, _codex_home, target, mut events) =
        history_fixture(&[1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 0, 1]).await?;
    app.local_settings.transcript_mode = TranscriptMode::Terminal;
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(1);
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    // Resume materializes the hand-written rollout into the server's item projection.
    // Exclude turns so the explicit hydration below remains the only history load.
    let _: ThreadResumeResponse = server
        .request_handle()
        .request_typed(ClientRequest::ThreadResume {
            request_id: server.next_request_id(),
            params: ThreadResumeParams {
                thread_id: target.thread_id.to_string(),
                exclude_turns: true,
                ..ThreadResumeParams::default()
            },
        })
        .await?;
    let mut thread = server
        .thread_read(target.thread_id, /*include_turns*/ false)
        .await?;
    server
        .hydrate_initial_thread_history(
            &mut thread,
            /*turn_cursor*/ None,
            /*item_cursor*/ None,
            Some(&app.config),
            Some(&app.local_settings),
            HistoryHydrationScope::Initial,
        )
        .await?;
    assert_eq!(
        thread
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .map(codex_app_server_protocol::ThreadItem::id)
            .collect::<Vec<_>>(),
        vec!["item-12-0"]
    );
    let old_cursor = server
        .begin_older_history_page(target.thread_id)
        .expect("older page");
    let page = server
        .thread_items_page(
            target.thread_id,
            /*turn_id*/ None,
            Some(old_cursor.clone()),
            /*limit*/ 2,
        )
        .await?;
    let items = server
        .apply_older_history_page(target.thread_id, &old_cursor, page, &mut thread.turns)
        .await?;
    assert_eq!(
        items.iter().map(|(_, item)| item.id()).collect::<Vec<_>>(),
        vec!["item-3-0", "item-5-0"]
    );
    assert_eq!(
        thread
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .map(codex_app_server_protocol::ThreadItem::id)
            .collect::<Vec<_>>(),
        vec!["item-3-0", "item-5-0", "item-12-0"]
    );
    let metadata = recorded_params(&requests, "thread/turns/list");
    assert_eq!(
        metadata
            .iter()
            .map(|params| params["limit"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![5, 2, 2, 1]
    );
    assert_eq!(
        recorded_params(&requests, "thread/read")
            .into_iter()
            .map(serde_json::from_value::<ThreadReadParams>)
            .collect::<Result<Vec<_>, _>>()?,
        vec![ThreadReadParams {
            thread_id: target.thread_id.to_string(),
            include_turns: false,
        }]
    );

    let cursor = server
        .begin_older_history_page(target.thread_id)
        .expect("next page");
    assert_ne!(old_cursor, cursor);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    // The response is stale even when its thread is no longer displayed. Ignore its error first.
    app.transcript_view.history = TranscriptHistoryState::LoadingOlder;
    let key = server.backend_id().thread(target.thread_id);
    for result in [
        Err("obsolete transport failure".to_string()),
        Ok(ThreadItemsListResponse {
            data: Vec::new(),
            next_cursor: None,
            backwards_cursor: None,
        }),
    ] {
        crate::boxed_future!(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::OlderThreadHistoryLoaded {
                key,
                cursor: old_cursor.clone(),
                result,
            },
        ))
        .await?;
        assert!(server.is_older_history_page_pending(target.thread_id, &cursor));
        assert_eq!(
            app.transcript_view.history,
            TranscriptHistoryState::LoadingOlder
        );
    }
    // A cold resume after reconnect replaces this pending page with a fresh first cursor.
    let settings = app.backend_settings();
    view_routing_tests::park_root(&mut app, &mut tui, key).await?;
    app.rotate_event_receiver(&mut events);
    assert!(app.thread_views.get(key).is_none());
    app.open_thread_for_navigation(
        &mut tui,
        &mut server,
        (&settings.config, &settings.local_settings),
        key.thread_id,
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    )
    .await?;
    let page = server.begin_older_history_page(key.thread_id);
    assert_eq!(page, Some(old_cursor));
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn history_hydration_archived_retry_uses_first_attempt_runtime_settings() -> Result<()> {
    for action in [
        SessionStartAction::Resume(
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
            crate::resume_permissions::ResumePermissions::default(),
        ),
        SessionStartAction::Fork(crate::app_server_session::ForkPermissionMode::InheritSaved),
    ] {
        for mode in [TranscriptMode::Terminal, TranscriptMode::Owned] {
            let (mut app, codex_home, mut target, _events) = history_fixture(&[500]).await?;
            app.config.tui_fullscreen_transcript = !mode.is_owned();
            app.config.tui_alternate_screen = codex_config::types::AltScreenMode::Always;
            app.config.terminal_resize_reflow.max_rows = TerminalResizeReflowMaxRows::Limit(1);
            app.local_settings.tui.terminal_resize_reflow_max_rows = Some(1);
            app.local_settings.transcript_mode = mode;
            let active_path = target.path.take().unwrap();
            let archived = codex_home.path().join("archived_sessions");
            std::fs::create_dir_all(&archived)?;
            let path = archived.join(active_path.file_name().unwrap());
            std::fs::rename(active_path, &path)?;
            target.path = Some(path);
            let (mut server, requests, proxy) = start_recording_app_server(
                &app.config,
                /*blocked_thread_list*/ None,
                /*failed_thread_name*/ None,
            )
            .await?;
            let initial = match action.clone() {
                SessionStartAction::Resume(settings, _) => {
                    server
                        .resume_thread(
                            &app.local_settings,
                            app.config.clone(),
                            target.thread_id,
                            settings,
                        )
                        .await
                }
                SessionStartAction::Fork(permission) => {
                    server
                        .fork_thread_with_permission_mode(
                            &app.local_settings,
                            app.config.clone(),
                            target.thread_id,
                            permission,
                        )
                        .await
                }
            };
            assert!(initial.is_err());
            target.backend_id = server.backend_id();
            let outcome = complete_session_start(
                &mut server,
                SessionStartConfig {
                    config: &app.config,
                    local_settings: &app.local_settings,
                },
                &target,
                action.clone(),
                initial,
                async || Ok(crate::unarchive_prompt::UnarchiveChoice::Unarchive),
            )
            .await?;
            let SessionStartOutcome::Started(started) = outcome else {
                panic!("retry starts session")
            };
            let count = started
                .turns
                .iter()
                .map(|turn| turn.items.len())
                .sum::<usize>();
            if mode.is_owned() {
                assert!(count > 1, "owned retry must use viewport budget");
            } else {
                assert_eq!(count, 1);
            }
            assert!(server.has_older_history(started.session.thread_id));
            let item_requests = recorded_params(&requests, "thread/items/list");
            let initial_limit = item_requests[0]["limit"].as_u64().unwrap();
            assert_eq!(initial_limit == 1, !mode.is_owned());
            assert_eq!(recorded_params(&requests, "thread/unarchive").len(), 1);
            server.shutdown().await?;
            proxy.await??;
        }
    }
    Ok(())
}

#[tokio::test]
async fn incomplete_history_blocks_transcript_copy_save_and_replacement() -> Result<()> {
    use super::realtime_requests::test_agent_message;
    use crate::app::agents_overview::tests::overview_thread;
    use crate::app_event::TranscriptExportDestination as Export;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ThreadStatus::Idle;
    use serde_json::json;

    let id = ThreadId::new();
    let mut full = overview_thread(id, /*parent_thread_id*/ None, "Cloud", Idle);
    let mut thread = full.clone();
    thread.history_mode = codex_app_server_protocol::ThreadHistoryMode::Paginated;
    let turn = test_turn("recent", TurnStatus::Completed, vec![]);
    let answer = test_agent_message("answer", "Newest answer");
    let prior = test_agent_message("prior", "Earlier answer");
    let newest = json!({"data": [{"turnId": "recent", "item": answer}], "nextCursor": "older"});
    let empty = json!({"data": [], "nextCursor": "older"});
    let orphan = json!({"data": [{"turnId": "missing", "item": prior}], "nextCursor": "more"});
    let gap = json!({"data": [{"turnId": "missing", "item": prior}], "nextCursor": "older"});
    full.turns = vec![test_turn("all", TurnStatus::Completed, vec![prior, answer])];
    let mut partial = full.clone();
    partial.turns[0].items_view = codex_app_server_protocol::TurnItemsView::Summary;
    partial.turns[0].items.truncate(1);
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let directory = tempdir()?;
    let path = directory.path().join("new.md");
    let backup = directory.path().join("backup.md");
    let recovered = directory.path().join("recovered.md");
    std::fs::write(&backup, "Previous export")?;
    app.configure_test_thread_quiet(id);
    app.transcript_cells = vec![plain_line_cell("Visible excerpt")];

    let create = Export::File(path.clone());
    let replace = Export::ReplaceFile(ExportConflict::new(&backup)?);
    let unsupported = || codex_app_server_protocol::JSONRPCErrorError {
        code: -32601,
        message: "method not found".to_string(),
        data: None,
    };
    // A repeated item cursor can coincide with an unsupported older-turn lookup.
    let mixed = vec![&newest, &gap];
    let older = Some("older-turns");
    for (destination, pages, turn_cursor, legacy) in [
        (Export::Clipboard, vec![&newest], None, &full),
        (Export::Clipboard, vec![&newest, &newest], None, &thread),
        (create.clone(), vec![&newest, &newest], None, &thread),
        (replace.clone(), vec![&newest, &newest], None, &thread),
        (Export::Clipboard, vec![&newest, &orphan], None, &thread),
        (Export::Clipboard, vec![&newest, &empty], None, &thread),
        (replace.clone(), vec![&newest], None, &thread),
        (Export::Clipboard, vec![&empty], None, &partial),
        (create.clone(), mixed.clone(), older, &thread),
        (create, mixed.clone(), older, &partial),
        (replace.clone(), mixed.clone(), older, &thread),
        (replace.clone(), mixed.clone(), older, &partial),
        (Export::Clipboard, mixed.clone(), older, &thread),
        (Export::Clipboard, mixed.clone(), older, &partial),
        (Export::File(recovered.clone()), mixed, older, &full),
    ] {
        while events.try_recv().is_ok() {}
        let event = AppEvent::ExportTranscript {
            destination,
            loaded_only: false,
        };
        let mut export = app.handle_event(&mut tui, &mut server, event);
        let mut pages = pages.into_iter();
        let mut requested_full_history = false;
        loop {
            let command = tokio::select! {
                result = &mut export => {
                    result?;
                    break;
                }
                command = commands.recv() => command.expect("history channel closed"),
            };
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected a history request");
            };
            let response = match *request {
                ClientRequest::ThreadRead { params, .. } if params.include_turns => {
                    requested_full_history = true;
                    Ok(json!({"thread": legacy}))
                }
                ClientRequest::ThreadRead { .. } => Ok(json!({"thread": thread})),
                ClientRequest::ThreadTurnsList { params, .. } if params.cursor.is_none() => {
                    Ok(json!({"data": [turn], "nextCursor": turn_cursor}))
                }
                ClientRequest::ThreadTurnsList { .. } => Err(unsupported()),
                ClientRequest::ThreadItemsList { .. } => {
                    pages.next().cloned().ok_or_else(unsupported)
                }
                other => panic!("unexpected request: {other:?}"),
            };
            command.response.send(Ok(response)).unwrap();
        }
        drop(export);
        app.finish_clipboard(&mut tui, &TuiEvent::Draw);
        if turn_cursor.is_some() {
            assert!(
                requested_full_history,
                "expected recovery after the unsupported turn lookup"
            );
        }
        if legacy != &full {
            insta::allow_duplicates! {
                insta::assert_snapshot!(next_history_message(&mut events), @"■ Export failed: could not load conversation history: some messages may be missing. Try /export again.");
            }
        }
    }
    // Replace was offered for a full export before the next turn started.
    app.chat_widget.handle_server_notification(
        turn_started_notification(id, "next"),
        /*replay_kind*/ None,
    );
    while events.try_recv().is_ok() {}
    let confirm = AppEvent::ExportTranscript {
        destination: replace,
        loaded_only: false,
    };
    app.handle_event(&mut tui, &mut server, confirm).await?;
    assert!(!path.try_exists()?);
    assert_eq!(std::fs::read_to_string(backup)?, "Previous export");
    insta::assert_snapshot!(next_history_message(&mut events), @"■ Export failed: A turn started. Wait for it to finish to export the full conversation.");
    let expected =
        "# Codex conversation\n\n## Assistant\n\nEarlier answer\n\n## Assistant\n\nNewest answer\n";
    assert_eq!(tui.clipboard.copied_text(PasteSource::Clipboard), expected);
    assert_eq!(std::fs::read_to_string(recovered)?, expected);
    Ok(())
}

#[tokio::test]
async fn cloud_complete_transcript_includes_error_from_an_older_zero_item_turn() -> Result<()> {
    use crate::app::agents_overview::tests::overview_thread;
    use crate::app::transcript_export::load_export_transcript;
    use crate::thread_transcript::RawReasoningVisibility::Hidden;
    use crate::thread_transcript::load_session_transcript;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ThreadItemsListCursor::Opaque;
    use codex_app_server_protocol::ThreadStatus::Idle;
    use serde_json::json;

    let id = ThreadId::new();
    let mut thread = overview_thread(id, /*parent_thread_id*/ None, "Cloud", Idle);
    thread.history_mode = codex_app_server_protocol::ThreadHistoryMode::Paginated;
    let failure = "offline failure with no items";
    let recent = json!({
        "id": "recent", "status": "failed", "itemsView": "notLoaded", "items": [],
        "error": {"message": "recent failure"}
    });
    let middle = test_turn("middle", TurnStatus::Completed, vec![]);
    let prior = json!({"type": "agentMessage", "id": "prior", "text": "older answer"});
    let answer = json!({"type": "agentMessage", "id": "item", "text": "exported answer"});
    let failed = json!({
        "id": "older", "status": "failed", "itemsView": "notLoaded", "items": [],
        "error": {"message": failure}
    });
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut interactive_thread = thread.clone();
    let service = tokio::spawn(async move {
        let mut turn_pages = Vec::new();
        let mut item_pages = Vec::new();
        while let Some(command) = commands.recv().await {
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected a history read")
            };
            let response = match *request {
                ClientRequest::ThreadTurnsList { .. } if item_pages.len() >= 4 => {
                    json!({"data": [test_turn("middle", TurnStatus::InProgress, vec![])], "nextCursor": null})
                }
                ClientRequest::ThreadItemsList { params, .. } if item_pages.len() >= 4 => {
                    item_pages.push(params.cursor.clone());
                    match params.cursor {
                        None => json!({"data": [{"turnId":"middle","item":{
                            "type":"userMessage","id":"z","content":[{"type":"text","text":"Question"}]
                        },"completedAtMs":2}],"nextCursor":"interactive"}),
                        Some(Opaque(cursor)) if cursor == "interactive" => json!({"data":[
                            {"turnId":"middle","item":{"type":"agentMessage","id":"b","text":""},"startedAtMs":1},
                            {"turnId":"middle","item":{"type":"agentMessage","id":"d","text":"Visible prefix"},"startedAtMs":1},
                            {"turnId":"middle","item":{"type":"agentMessage","id":"c","text":""},"startedAtMs":1},
                            {"turnId":"middle","item":{"type":"agentMessage","id":"a","text":"Earlier prefix"},"startedAtMs":1}
                        ],"nextCursor":null}),
                        other => panic!("unexpected interactive cursor {other:?}"),
                    }
                }
                ClientRequest::ThreadRead { .. } => json!({"thread": thread}),
                ClientRequest::ThreadTurnsList { params, .. } => {
                    let page = match params.cursor.as_deref() {
                        None => json!({"data": [recent], "nextCursor": "overlap"}),
                        Some("overlap") => json!({"data": [recent], "nextCursor": "middle"}),
                        Some("middle") => json!({"data": [middle], "nextCursor": "older"}),
                        Some("older") => json!({"data": [failed], "nextCursor": "older"}),
                        other => panic!("unexpected metadata cursor {other:?}"),
                    };
                    turn_pages.push((params.cursor, params.limit));
                    page
                }
                ClientRequest::ThreadItemsList { params, .. } => {
                    item_pages.push(params.cursor.clone());
                    match params.cursor {
                        None => json!({"data": [
                        {"turnId": "recent", "item": answer}, {"turnId": "middle", "item": prior}
                    ], "nextCursor": "end"}),
                        Some(Opaque(cursor)) if cursor == "end" => {
                            json!({"data": [{"turnId": "middle", "item": {
                            "type":"agentMessage", "id":"first", "text":"first answer"
                        }}], "nextCursor": null})
                        }
                        other => panic!("unexpected item cursor {other:?}"),
                    }
                }
                ClientRequest::PluginInstalled { .. } => json!({"marketplaces":[]}),
                ClientRequest::ThreadBackgroundTerminalsList { .. } => {
                    json!({"data": [], "nextCursor": null})
                }
                other => panic!("unexpected request: {other:?}"),
            };
            command.response.send(Ok(Ok(response))).unwrap();
        }
        (turn_pages, item_pages)
    });
    let cells = load_session_transcript(&mut server, id, Hidden, /*config*/ None).await?;
    let rendered = lines_to_single_string(&cells[0].display_lines(/*width*/ 80));
    insta::assert_snapshot!(rendered, @"■ offline failure with no items");
    assert_eq!(cells.len(), 5);
    for (cell, expected) in cells[1..].iter().zip([
        "first answer",
        "older answer",
        "exported answer",
        "recent failure",
    ]) {
        assert!(lines_to_single_string(&cell.display_lines(/*width*/ 80)).contains(expected));
    }
    let exported = load_export_transcript(&mut server, id, Hidden, /*config*/ None, vec![])
        .await
        .expect("export history");
    assert_eq!(exported.len(), 3);
    for (cell, expected) in exported
        .iter()
        .zip(["first answer", "older answer", "exported answer"])
    {
        assert!(lines_to_single_string(&cell.raw_lines()).contains(expected));
    }
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.app_server_target = AppServerTarget::Cloud;
    app.local_settings.transcript_mode = TranscriptMode::Terminal;
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(1);
    interactive_thread.cwd = app.config.cwd.clone().into();
    server
        .hydrate_initial_thread_history(
            &mut interactive_thread,
            /*turn_cursor*/ None,
            /*item_cursor*/ None,
            Some(&app.config),
            Some(&app.local_settings),
            HistoryHydrationScope::Initial,
        )
        .await?;
    app.bind_test_backend(server.backend_id());
    app.enqueue_primary_thread_session(
        test_thread_session(id, app.config.cwd.to_path_buf()),
        interactive_thread.turns,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let cursor = server.begin_older_history_page(id).expect("older page");
    let page = server
        .thread_items_page(
            id,
            /*turn_id*/ None,
            Some(cursor.clone()),
            /*limit*/ 100,
        )
        .await?;
    app.handle_older_history_page(&mut tui, &mut server, id, &cursor, Ok(page))
        .await?;
    for (item_id, text) in [
        ("a", "Earlier final answer"),
        ("c", "Previously empty answer"),
        ("d", r#"::git-stage{cwd="/repo"}"#),
        ("b", "Later answer"),
    ] {
        let payload: ThreadItemPayload =
            serde_json::from_value(json!({"type":"agentMessage","id":item_id,"text":text}))?;
        let completed = codex_app_server_protocol::ItemCompletedNotification::new(
            id.to_string(),
            "middle".into(),
            payload,
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 3,
        );
        app.enqueue_thread_notification(id, ServerNotification::ItemCompleted(completed))
            .await?;
        let event = app.pop_active_thread_event().unwrap();
        app.handle_thread_event_now(event);
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    }
    let replies = app
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .filter(|line| line.starts_with("• "))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(replies, @"
    • Earlier final answer
    • Previously empty answer
    • Later answer
    ");
    assert_eq!(
        app.chat_widget.last_agent_markdown_text(),
        Some("Later answer")
    );
    drop(app);
    drop(server);
    let (turn_pages, item_pages) = service.await?;
    assert_eq!(
        item_pages,
        [
            None,
            Some(Opaque("end".into())),
            None,
            Some(Opaque("end".into())),
            None,
            Some(Opaque("interactive".into())),
        ]
    );
    assert_eq!(
        turn_pages,
        [
            (None, Some(5)),
            (Some("overlap".into()), Some(1)),
            (Some("middle".into()), Some(1)),
            (Some("older".into()), Some(100)),
            (None, Some(5)),
            (Some("overlap".into()), Some(1)),
            (Some("middle".into()), Some(1)),
        ]
    );
    Ok(())
}
