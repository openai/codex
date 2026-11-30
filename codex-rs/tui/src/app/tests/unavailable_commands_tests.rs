//! Recovery commands remain usable when only the current conversation is unavailable.

use super::active_reconnect::drain_history;
use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_shell_command_reports_error_and_allows_next_prompt() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.active_thread_id = Some(thread_id);
    app.app_server_target = AppServerTarget::Cloud;
    app.chat_widget
        .handle_thread_session_quiet(test_thread_session(thread_id, app.config.cwd.to_path_buf()));
    let (client, mut requests, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut session = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    while events.try_recv().is_ok() {}
    while ops.try_recv().is_ok() {}

    app.chat_widget
        .restore_user_message_to_composer("First prompt".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(matches!(ops.try_recv()?, Op::UserTurn { .. }));
    app.chat_widget.handle_server_notification(
        turn_started_notification(thread_id, "turn-1"),
        /*replay_kind*/ None,
    );
    app.chat_widget.handle_server_notification(
        turn_completed_notification(thread_id, "turn-1", TurnStatus::Completed),
        /*replay_kind*/ None,
    );
    while events.try_recv().is_ok() {}

    app.chat_widget
        .restore_user_message_to_composer("! pwd".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let shell = ops.try_recv()?;
    assert!(matches!(&shell, Op::RunUserShellCommand { command } if command == "pwd"));
    let result = tokio::select! {
        result = Box::pin(app.handle_event(&mut tui, &mut session, AppEvent::CodexOp(shell))) => result?,
        _ = requests.recv() => panic!("Cloud shell command unexpectedly sent a request"),
    };
    assert!(matches!(result, AppRunControl::Continue));
    assert_snapshot!(next_history_message(&mut events), @"■ Shell commands starting with ! are unavailable in Cloud conversations.");
    assert_eq!(app.active_thread_id, Some(thread_id));

    app.chat_widget
        .restore_user_message_to_composer("Continue the conversation".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(matches!(ops.try_recv()?, Op::UserTurn { .. }));
    Ok(())
}

#[tokio::test]
async fn unavailable_thread_routes_local_and_recovery_commands() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let id = ThreadId::new();
    app.active_thread_id = Some(id);
    app.primary_thread_id = Some(id);
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:1")?,
    };
    app.chat_widget
        .handle_thread_session(test_thread_session(id, app.config.cwd.to_path_buf()));
    app.ensure_thread_channel(id).mark_replay_only();
    app.chat_widget
        .restore_user_message_to_composer("pending input".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    app.chat_widget
        .restore_user_message_to_composer("keep queued input".into());
    app.chat_widget.handle_key_event(KeyCode::Tab.into());
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["keep queued input"]
    );
    app.chat_widget.pause_unavailable_thread();
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["pending input", "keep queued input"]
    );
    app.chat_widget
        .set_local_worktree_operations(/*enabled*/ false);
    let mut session = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    while events.try_recv().is_ok() {}
    while ops.try_recv().is_ok() {}

    for command in [
        "/new",
        "/clear recovery",
        "/resume",
        "/agents",
        "/subagents",
        "/raw on",
        "/warnings",
        "/quit",
        "/exit",
    ] {
        app.chat_widget
            .restore_user_message_to_composer(command.into());
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
            .await?;
        let mut dispatched = false;
        while let Ok(event) = events.try_recv() {
            dispatched |= matches!((command, &event),
                ("/clear recovery", AppEvent::ClearUi { name: Some(name) }) if name == "recovery"
            );
            dispatched |= matches!(
                (command, &event),
                ("/new", AppEvent::NewSession { name: None })
                    | ("/resume", AppEvent::OpenResumePicker)
                    | ("/agents", AppEvent::OpenAgentsOverview)
                    | ("/subagents", AppEvent::OpenAgentPicker)
                    | ("/raw on", AppEvent::RawOutputModeChanged { enabled: true })
                    | ("/warnings", AppEvent::OpenWarnings)
                    | ("/quit" | "/exit", AppEvent::Exit(_))
            );
        }
        assert!(dispatched, "{command}");
        assert!(ops.try_recv().is_err(), "{command}");
    }

    app.chat_widget
        .restore_user_message_to_composer("/pwd".into());
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    let history = drain_history(&mut app, &mut tui, &mut session, &mut events).await?;
    assert!(history.contains("Current working directory:"));
    assert_snapshot!(
        "unavailable_thread_local_command",
        history.replace(&app.config.cwd.display().to_string(), "/project")
    );

    app.chat_widget
        .restore_user_message_to_composer("/status".into());
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    assert_eq!(
        drain_history(&mut app, &mut tui, &mut session, &mut events).await?,
        history
    );
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Model:"));
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    assert!(app.chat_widget.composer_is_empty());
    assert!(ops.try_recv().is_err());

    let input = app.chat_widget.capture_thread_input_state();
    app.chat_widget
        .restore_user_message_to_composer("/copy".into());
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, AppEvent::CodexOp(_)));
        app.handle_event(&mut tui, &mut session, event).await?;
    }
    assert_eq!(app.chat_widget.capture_thread_input_state(), input);
    assert!(ops.try_recv().is_err());

    for offline in [false, true] {
        app.reconnect.offline = offline;
        for draft in if offline {
            vec!["/new", "/clear", "/status"]
        } else {
            vec!["keep my draft", "/review", "/rename changed"]
        } {
            app.handle_tui_event(
                &mut tui,
                &mut session,
                TuiEvent::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            )
            .await?;
            app.chat_widget
                .restore_user_message_to_composer(draft.into());
            app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
                .await?;
            assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
            assert!(events.try_recv().is_err());
            assert!(ops.try_recv().is_err());
        }
    }
    session.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn unavailable_thread_new_and_clear_start_a_writable_session() -> Result<()> {
    for (command, activity) in ["/new", "/clear"]
        .into_iter()
        .flat_map(|command| ["idle", "review", "mcp"].map(|activity| (command, activity)))
    {
        let (mut app, mut events, _) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        app.active_thread_id = Some(id);
        app.primary_thread_id = Some(id);
        app.app_server_target = AppServerTarget::Remote {
            endpoint: crate::resolve_remote_addr("ws://127.0.0.1:1")?,
        };
        app.chat_widget
            .handle_thread_session(test_thread_session(id, app.config.cwd.to_path_buf()));
        app.ensure_thread_channel(id).mark_replay_only();
        match activity {
            "review" => app.chat_widget.replay_thread_turns(
                vec![test_turn(
                    "review",
                    TurnStatus::InProgress,
                    vec![ThreadItemPayload::EnteredReviewMode {
                        id: "review-start".into(),
                        review: "changes against main".into(),
                    }],
                )],
                ReplayKind::ResumeInitialMessages,
            ),
            "mcp" => app.chat_widget.handle_server_notification(
                ServerNotification::McpServerStatusUpdated(McpServerStatusUpdatedNotification {
                    environment_id: None,
                    thread_id: Some(id.to_string()),
                    name: "slow".into(),
                    status: McpServerStartupState::Starting,
                    duration_ms: None,
                    error: None,
                    failure_reason: None,
                }),
                /*replay_kind*/ None,
            ),
            _ => {}
        }
        app.chat_widget.pause_unavailable_thread();
        app.chat_widget
            .set_local_worktree_operations(/*enabled*/ false);
        let mut session = start_config_write_test_app_server(&app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.pause_events();
        while events.try_recv().is_ok() {}
        app.chat_widget
            .restore_user_message_to_composer(command.into());
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
            .await?;
        while let Ok(event) = events.try_recv() {
            if matches!(
                event,
                AppEvent::NewSession { .. } | AppEvent::ClearUi { .. }
            ) {
                app.handle_event(&mut tui, &mut session, event).await?;
                break;
            }
        }
        let new_id = app.chat_widget.thread_id().expect("new thread");
        assert_ne!(new_id, id, "{command}");
        assert!(!app.thread_unavailable(new_id), "{command}");
        session.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn argument_popup_tracks_thread_availability_before_the_next_key() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let id = ThreadId::new();
    app.active_thread_id = Some(id);
    app.primary_thread_id = Some(id);
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:1")?,
    };
    app.chat_widget
        .handle_thread_session(test_thread_session(id, app.config.cwd.to_path_buf()));
    app.ensure_thread_channel(id).mark_live();
    app.chat_widget
        .restore_user_message_to_composer("/mcp ".into());
    assert!(!app.chat_widget.no_modal_or_popup_active());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let size = tui.terminal.last_known_screen_size;

    app.ensure_thread_channel(id).mark_replay_only();
    app.handle_draw_pre_render(&mut tui, size)?;
    app.chat_widget.pre_draw_tick();
    assert!(app.chat_widget.no_modal_or_popup_active());

    app.ensure_thread_channel(id).mark_live();
    app.handle_draw_pre_render(&mut tui, size)?;
    app.chat_widget.pre_draw_tick();
    assert!(!app.chat_widget.no_modal_or_popup_active());

    app.reconnect.offline = true;
    app.handle_draw_pre_render(&mut tui, size)?;
    app.chat_widget.pre_draw_tick();
    assert!(app.chat_widget.no_modal_or_popup_active());

    app.reconnect.offline = false;
    app.handle_draw_pre_render(&mut tui, size)?;
    app.chat_widget.pre_draw_tick();
    assert!(!app.chat_widget.no_modal_or_popup_active());
    Ok(())
}
