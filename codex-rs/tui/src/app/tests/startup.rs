use super::session_lifecycle_requests::recorded_params;
use super::session_lifecycle_requests::start_recording_remote_app_server;
use super::*;
use crate::ThreadParamsMode;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::BottomPane;
use crate::bottom_pane::BottomPaneParams;
use crate::tui::FrameRequester;
use app_test_support::create_fake_parented_rollout_with_source;
use codex_app_server_protocol::ToolRequestUserInputOption;
use codex_app_server_protocol::ToolRequestUserInputQuestion;
use codex_utils_approval_presets::builtin_approval_presets;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;

#[tokio::test]
async fn windows_sandbox_setup_uses_local_app_server_connection() {
    let mut app = make_test_app().await;
    app.chat_widget.windows_sandbox_local_server = true;
    assert!(app.windows_sandbox_setup_is_local());

    let endpoint = crate::RemoteAppServerEndpoint::WebSocket {
        websocket_url: "ws://127.0.0.1:4500".to_string(),
        auth_token: None,
    };
    app.app_server_target = crate::AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: endpoint.clone(),
    };
    assert!(app.windows_sandbox_setup_is_local());

    app.app_server_target = crate::AppServerTarget::Remote { endpoint };
    assert!(!app.windows_sandbox_setup_is_local());
}

#[tokio::test]
async fn windows_sandbox_setup_uses_observed_thread_host() {
    let mut app = make_test_app().await;
    app.chat_widget.windows_sandbox_local_server = true;
    app.chat_widget.windows_sandbox_elevated_setup_complete = true;
    for (ids, expected) in [
        (None, WindowsSandboxHost::Unknown),
        (Some(vec![]), WindowsSandboxHost::Unknown),
        (
            Some(vec![codex_exec_server::LOCAL_ENVIRONMENT_ID]),
            WindowsSandboxHost::Local,
        ),
        (Some(vec!["remote"]), WindowsSandboxHost::Remote),
        (
            Some(vec!["remote", codex_exec_server::LOCAL_ENVIRONMENT_ID]),
            WindowsSandboxHost::Mixed,
        ),
    ] {
        let environments = ids.map(|ids| {
            ids.into_iter()
                .map(|id| codex_app_server_protocol::ThreadEnvironment {
                    environment_id: id.to_string(),
                    cwd: codex_utils_absolute_path::AbsolutePathBuf::try_from(std::env::temp_dir())
                        .unwrap()
                        .into(),
                    runtime_workspace_roots: Vec::new(),
                })
                .collect::<Vec<_>>()
        });
        let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
        session.windows_sandbox_host =
            crate::windows_sandbox::host_from_environments(environments.as_deref());
        app.configure_test_session(session);
        assert!(app.chat_widget.windows_sandbox_elevated_setup_complete);
        assert_eq!(app.windows_sandbox_host(), expected);
        assert_eq!(
            app.windows_sandbox_setup_is_local(),
            expected == WindowsSandboxHost::Local
        );
    }
    app.chat_widget.windows_sandbox_host = WindowsSandboxHost::Local;
    app.chat_widget.windows_sandbox_local_server = false;
    assert!(!app.windows_sandbox_setup_is_local());
}

#[tokio::test]
async fn uncertain_windows_sandbox_setup_keeps_intent_and_input_locked() {
    use crate::app_event::WindowsSandboxEnableMode;
    use codex_app_server_protocol::WindowsSandboxSetupStartResponse;
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");

    for response in [
        Ok(Err(TypedRequestError::Transport {
            method: "windowsSandbox/setupStart".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::BrokenPipe, "connection closed"),
        })),
        tokio::time::timeout(
            Duration::ZERO,
            std::future::pending::<
                std::result::Result<WindowsSandboxSetupStartResponse, TypedRequestError>,
            >(),
        )
        .await,
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        while events.try_recv().is_ok() {}
        app.windows_sandbox.pending_setup =
            Some((WindowsSandboxEnableMode::Elevated, preset.clone(), None));
        app.windows_sandbox.setup_started_at = Some(Instant::now());
        app.chat_widget.show_windows_sandbox_setup_status();
        let transport_error = matches!(&response, Ok(Err(TypedRequestError::Transport { .. })));

        app.finish_windows_sandbox_setup_start(response);

        assert!(app.windows_sandbox.pending_setup.is_some());
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(app.chat_widget.composer_text_with_pending().is_empty());
        let cell = match events.try_recv() {
            Ok(AppEvent::InsertHistoryCell(cell)) => cell,
            other => panic!("expected setup error message, got {other:?}"),
        };
        let rendered = lines_to_single_string(&cell.display_lines(/*width*/ 160));
        if transport_error {
            insta::assert_snapshot!(rendered, @"■ Windows sandbox setup response was lost. Waiting for completion or reconnection.");
        } else {
            insta::assert_snapshot!(rendered, @"■ Windows sandbox setup request timed out. Waiting for completion; restart Codex if it does not finish.");
        }
    }
}

#[tokio::test]
async fn windows_sandbox_setup_completion_requires_matching_pending_mode() -> Result<()> {
    use crate::app_event::WindowsSandboxEnableMode;
    use codex_app_server_protocol::WindowsSandboxSetupCompletedNotification;
    use codex_app_server_protocol::WindowsSandboxSetupMode;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.chat_widget.windows_sandbox_local_server = true;
    while events.try_recv().is_ok() {}
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");
    app.windows_sandbox.pending_setup = Some((WindowsSandboxEnableMode::Elevated, preset, None));
    app.windows_sandbox.setup_started_at = Some(Instant::now());
    app.chat_widget.select_permission_profile(":workspace");
    let AppEvent::FetchPermissionProfiles { request_id, .. } = events.try_recv()? else {
        panic!("expected profile discovery");
    };
    let thread_view = app.thread_views.current_mut();
    thread_view.chat_widget.on_permission_profiles_loaded(
        request_id,
        Ok(crate::permission_discovery::PermissionDiscovery::local(
            thread_view.chat_widget.config_ref(),
        )),
    );
    while events.try_recv().is_ok() {}
    let mut tui = crate::tui::test_support::make_test_tui()?;

    for mode in [
        WindowsSandboxSetupMode::Unelevated,
        WindowsSandboxSetupMode::Elevated,
    ] {
        app.handle_app_server_event(
            &app_server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                ServerNotification::WindowsSandboxSetupCompleted(
                    WindowsSandboxSetupCompletedNotification {
                        mode,
                        success: true,
                        error: None,
                    },
                ),
            )),
        )
        .await;
        assert!(app.windows_sandbox.pending_setup.is_some());
    }
    assert!(!app.chat_widget.windows_sandbox_elevated_setup_complete);
    assert!(app.windows_sandbox_blocks_thread_switch());
    assert!(matches!(
        events.try_recv(),
        Ok(AppEvent::EnableWindowsSandboxForAgentMode {
            mode: WindowsSandboxEnableMode::Elevated,
            ..
        })
    ));
    assert!(events.try_recv().is_err());

    // Completion can overtake this close event; selection still belongs to the queued handler.
    app.handle_event(&mut tui, &mut app_server, AppEvent::SettingsSelectionClosed)
        .await?;
    assert!(
        app.chat_widget
            .inline_permission_profile_selection_pending()
    );

    app_server.shutdown().await?;
    Ok(())
}

fn startup_bottom_pane() -> (BottomPane, UnboundedReceiver<AppEvent>) {
    let (app_event_tx, app_event_rx) = unbounded_channel();
    (
        BottomPane::new(BottomPaneParams {
            app_event_tx: AppEventSender::new(app_event_tx),
            frame_requester: FrameRequester::test_dummy(),
            has_input_focus: true,
            enhanced_keys_supported: false,
            placeholder_text: "Ask Codex to do anything".to_string(),
            disable_paste_burst: true,
            animations_enabled: true,
            effects: Default::default(),
            skills: None,
        }),
        app_event_rx,
    )
}

#[tokio::test]
async fn late_startup_palette_refreshes_only_automatic_theme() {
    use crate::markdown_render::render_markdown_text;
    use crate::terminal_palette::with_test_default_colors;

    let mut app = make_test_app().await;
    app.local_settings.tui.theme = None;
    with_test_default_colors(/*colors*/ None, || {
        app.restore_runtime_theme_from_config();
        app.chat_widget.setup_status_line(
            vec![crate::bottom_pane::StatusLineItem::ModelName],
            /*use_theme_colors*/ true,
        );
    });
    let colors = crate::terminal_probe::DefaultColors {
        fg: (56, 58, 66),
        bg: (250, 250, 250),
    };
    with_test_default_colors(colors, || {
        let mocha = render_markdown_text("Use `codex`");
        app.apply_startup_palette();
        let status = app
            .chat_widget
            .status_line_content()
            .unwrap()
            .as_native()
            .unwrap();
        let model_color = status.line.spans[0].style.fg;
        insta::assert_debug_snapshot!((render_markdown_text("Use `codex`"), model_color));

        app.local_settings.tui.theme = Some("catppuccin-mocha".to_string());
        app.restore_runtime_theme_from_config();
        app.apply_startup_palette();
        assert_eq!(render_markdown_text("Use `codex`"), mocha);
    });
}

#[tokio::test]
async fn terminal_color_probe_waits_for_startup_sandbox_choice() {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.startup_protected_input_boundary = true;
    while app_event_rx.try_recv().is_ok() {}

    assert!(app.ready_for_terminal_color_probe(/*has_pending_app_events*/ false));
    assert!(!app.ready_for_terminal_color_probe(/*has_pending_app_events*/ true));

    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");
    app.chat_widget
        .open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);

    assert!(!app.ready_for_terminal_color_probe(/*has_pending_app_events*/ false));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert!(!app.ready_for_terminal_color_probe(/*has_pending_app_events*/ false));
    assert!(app_event_rx.try_recv().is_err());

    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app_event_rx.try_recv(),
        Ok(AppEvent::BeginWindowsSandboxLegacySetup { .. })
    ));
    assert!(app.ready_for_terminal_color_probe(/*has_pending_app_events*/ false));
}

#[test]
fn startup_waiting_gate_is_only_for_fresh_or_exit_session_selection() {
    assert_eq!(
        App::should_wait_for_initial_session(&SessionSelection::StartFresh),
        true
    );
    assert_eq!(
        App::should_wait_for_initial_session(&SessionSelection::Exit),
        true
    );
    assert!(!App::should_wait_for_initial_session(
        &SessionSelection::AgentsOverview
    ));
    assert_eq!(
        App::should_wait_for_initial_session(&SessionSelection::Resume(
            crate::resume_picker::SessionTarget {
                backend_id: crate::backend_id::BackendId::new(),
                path: Some(PathBuf::from("/tmp/restore")),
                thread_id: ThreadId::new(),
                cwd: None,
                history_mode: None,
            }
        )),
        false
    );
    assert_eq!(
        App::should_wait_for_initial_session(&SessionSelection::Fork(
            crate::resume_picker::SessionTarget {
                backend_id: crate::backend_id::BackendId::new(),
                path: Some(PathBuf::from("/tmp/fork")),
                thread_id: ThreadId::new(),
                cwd: None,
                history_mode: None,
            }
        )),
        false
    );
}

#[test]
fn startup_paused_goal_prompt_gate_is_only_for_quiet_resume() {
    let resume = SessionSelection::Resume(crate::resume_picker::SessionTarget {
        backend_id: crate::backend_id::BackendId::new(),
        path: Some(PathBuf::from("/tmp/restore")),
        thread_id: ThreadId::new(),
        cwd: None,
        history_mode: None,
    });
    let fork = SessionSelection::Fork(crate::resume_picker::SessionTarget {
        backend_id: crate::backend_id::BackendId::new(),
        path: Some(PathBuf::from("/tmp/fork")),
        thread_id: ThreadId::new(),
        cwd: None,
        history_mode: None,
    });
    let no_images: Vec<PathBuf> = Vec::new();
    let initial_images = vec![PathBuf::from("/tmp/image.png")];

    assert!(App::should_prompt_for_paused_goal_after_startup_resume(
        &resume, &None, &no_images
    ));
    assert!(!App::should_prompt_for_paused_goal_after_startup_resume(
        &resume,
        &Some("continue from here".to_string()),
        &no_images
    ));
    assert!(!App::should_prompt_for_paused_goal_after_startup_resume(
        &resume,
        &None,
        &initial_images
    ));
    assert!(!App::should_prompt_for_paused_goal_after_startup_resume(
        &SessionSelection::StartFresh,
        &None,
        &no_images
    ));
    assert!(!App::should_prompt_for_paused_goal_after_startup_resume(
        &fork, &None, &no_images
    ));
}

#[test]
fn startup_waiting_gate_holds_active_thread_events_until_primary_thread_configured() {
    let mut wait_for_initial_session =
        App::should_wait_for_initial_session(&SessionSelection::StartFresh);
    assert_eq!(wait_for_initial_session, true);
    assert_eq!(
        App::should_handle_active_thread_events(
            wait_for_initial_session,
            /*has_queued_events*/ true
        ),
        false
    );

    assert_eq!(
        App::should_stop_waiting_for_initial_session(
            wait_for_initial_session,
            /*root_thread_id*/ None
        ),
        false
    );
    if App::should_stop_waiting_for_initial_session(wait_for_initial_session, Some(ThreadId::new()))
    {
        wait_for_initial_session = false;
    }
    assert_eq!(wait_for_initial_session, false);

    assert_eq!(
        App::should_handle_active_thread_events(
            wait_for_initial_session,
            /*has_queued_events*/ true
        ),
        true
    );
}

#[test]
fn startup_waiting_gate_not_applied_for_resume_or_fork_session_selection() {
    let wait_for_resume = App::should_wait_for_initial_session(&SessionSelection::Resume(
        crate::resume_picker::SessionTarget {
            backend_id: crate::backend_id::BackendId::new(),
            path: Some(PathBuf::from("/tmp/restore")),
            thread_id: ThreadId::new(),
            cwd: None,
            history_mode: None,
        },
    ));
    assert_eq!(
        App::should_handle_active_thread_events(wait_for_resume, /*has_queued_events*/ true),
        true
    );
    let wait_for_fork = App::should_wait_for_initial_session(&SessionSelection::Fork(
        crate::resume_picker::SessionTarget {
            backend_id: crate::backend_id::BackendId::new(),
            path: Some(PathBuf::from("/tmp/fork")),
            thread_id: ThreadId::new(),
            cwd: None,
            history_mode: None,
        },
    ));
    assert_eq!(
        App::should_handle_active_thread_events(wait_for_fork, /*has_queued_events*/ true),
        true
    );
}

#[tokio::test]
async fn queued_startup_requests_block_terminal_input_after_draft_handoff() -> Result<()> {
    for user_input in [false, true] {
        let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
        app.startup_protected_input_boundary = true;
        let thread_id = ThreadId::new();
        app.enqueue_primary_thread_session(
            test_thread_session(thread_id, test_path_buf("/tmp/project")),
            Vec::new(),
        )
        .await?;
        while app_event_rx.try_recv().is_ok() {}

        let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
        startup_pane.set_composer_text("draft".to_string(), Vec::new(), Vec::new());
        let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
        app.chat_widget
            .restore_startup_draft_when_ready(&mut pending_startup_draft);
        assert!(pending_startup_draft.is_none());
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
        assert!(!app.has_queued_startup_protected_request());

        let request = if user_input {
            request_user_input_request(thread_id, "turn-1", "call-1")
        } else {
            exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None)
        };
        let _ = app
            .threads
            .pending_app_server_requests
            .note_server_request(&request);
        app.enqueue_thread_request(thread_id, request).await?;

        assert!(app.has_queued_thread_events());
        assert!(
            app.has_queued_startup_protected_request(),
            "a queued protected startup request must be handled before terminal input"
        );
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
        while let Ok(op) = op_rx.try_recv() {
            assert!(
                !matches!(
                    op,
                    Op::UserTurn { .. } | Op::ExecApproval { .. } | Op::UserInputAnswer { .. }
                ),
                "terminal input must not submit or answer the queued protected request: {op:?}"
            );
        }

        let event = app
            .pop_active_thread_event()
            .expect("protected request should be queued on the active thread");
        app.handle_thread_event_now(event);

        assert!(
            !app.has_queued_startup_protected_request(),
            "terminal polling must resume after the protected event is drained"
        );
        assert!(app.startup_protected_input_boundary);
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");

        app.startup_protected_input_boundary = false;
        app.enqueue_thread_request(
            thread_id,
            exec_approval_request(thread_id, "turn-2", "call-2", /*approval_id*/ None),
        )
        .await?;
        assert!(
            !app.has_queued_startup_protected_request(),
            "ordinary post-startup protected requests must not block terminal input"
        );
    }

    Ok(())
}

#[tokio::test]
async fn queued_startup_requests_block_draft_restore_until_drained() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.startup_protected_input_boundary = true;
    let thread_id = ThreadId::new();
    let request = exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None);
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&request);
    app.startup_events
        .push_back(ThreadBufferedEvent::Request(Box::new(request)));

    assert!(app.has_queued_startup_protected_request());

    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;
    while app_event_rx.try_recv().is_ok() {}
    assert!(app.has_queued_startup_protected_request());

    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.set_composer_text("draft".to_string(), Vec::new(), Vec::new());
    let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
    if app_event_rx.is_empty() && !app.has_queued_startup_protected_request() {
        app.chat_widget
            .restore_startup_draft_when_ready(&mut pending_startup_draft);
    }

    assert!(pending_startup_draft.is_some());
    assert!(app.chat_widget.composer_is_empty());

    let event = app
        .pop_active_thread_event()
        .expect("protected request should be queued on the active thread");
    app.handle_thread_event_now(event);

    assert!(!app.has_queued_startup_protected_request());
    assert!(app.chat_widget.has_active_view());
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);
    assert!(pending_startup_draft.is_some());
    assert!(app.chat_widget.composer_is_empty());

    Ok(())
}

#[tokio::test]
async fn startup_draft_handoff_keeps_approval_shortcuts_in_recently_active_composer() -> Result<()>
{
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;

    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);

    assert!(pending_startup_draft.is_none());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "x");

    let approval_request =
        exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None);
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&approval_request);
    app.enqueue_thread_request(thread_id, approval_request)
        .await?;
    let approval_event = app
        .pop_active_thread_event()
        .expect("approval should be queued on the active thread");
    app.handle_thread_event_now(approval_event);

    assert!(!app.chat_widget.has_active_view());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.chat_widget.composer_text_with_pending(), "xy");

    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(event, AppEvent::SubmitThreadOp { .. }),
            "startup typeahead should not approve a newly buffered request: {event:?}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn startup_draft_delayed_approval_becomes_protected_on_redraw() -> Result<()> {
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    app.startup_protected_input_boundary = true;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::RemoteAppServerEndpoint::WebSocket {
            websocket_url: "ws://127.0.0.1:1".into(),
            auth_token: None,
        },
    };
    app.begin_reconnect();
    assert!(app.startup_protected_input_boundary);
    // The replacement connection replays the protected request after the old request was dropped.
    app.reconnect.offline = false;

    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.set_composer_text("draft".to_string(), Vec::new(), Vec::new());
    let mut draft = startup_pane.composer_draft_snapshot();
    draft.last_composer_activity_at = Some(Instant::now() - Duration::from_millis(/*millis*/ 950));
    let mut pending_startup_draft = Some(draft);
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);
    // The warning panel owns input but must not mask a later protected modal.
    app.chat_widget.open_warnings(&[]);

    let approval_request =
        exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None);
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&approval_request);
    app.enqueue_thread_request(thread_id, approval_request)
        .await?;
    let approval_event = app
        .pop_active_thread_event()
        .expect("approval should be queued on the active thread");
    app.handle_thread_event_now(approval_event);
    assert!(app.chat_widget.has_active_view());
    assert!(!app.chat_widget.has_active_modal());
    assert!(app.startup_pending_protected_request);

    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
    )
    .await?;
    assert!(app.startup_protected_input_boundary);
    assert!(app.startup_pending_protected_request);

    tokio::time::sleep(Duration::from_millis(/*millis*/ 1100)).await;
    let redraw_result = app
        .handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
        .await;

    assert!(app.chat_widget.has_active_modal());
    assert!(!tui.terminal.viewport_area.is_empty());
    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(event, AppEvent::SubmitThreadOp { .. }),
            "revealing a delayed startup approval must not submit a decision: {event:?}"
        );
    }
    while let Ok(op) = op_rx.try_recv() {
        assert!(
            !matches!(op, Op::ExecApproval { .. } | Op::UserInputAnswer { .. }),
            "revealing a delayed startup approval must not answer it: {op:?}"
        );
    }
    if let Err(error) = redraw_result {
        tracing::debug!(error = %error, "test terminal cannot quarantine interactive input");
    } else {
        assert!(!app.startup_pending_protected_request);
    }

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn remotely_resolved_startup_approvals_release_the_draft_after_the_last_request() -> Result<()>
{
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.startup_protected_input_boundary = true;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.chat_widget.handle_paste("x".to_string());

    for (request_id, item_id) in [(1, "call-1"), (2, "call-2")] {
        let mut request =
            exec_approval_request(thread_id, "turn-1", item_id, /*approval_id*/ None);
        let ServerRequest::CommandExecutionRequestApproval {
            request_id: approval_request_id,
            ..
        } = &mut request
        else {
            unreachable!("exec approval helper should return an exec approval");
        };
        *approval_request_id = AppServerRequestId::Integer(request_id);
        let _ = app
            .threads
            .pending_app_server_requests
            .note_server_request(&request);
        app.handle_thread_event_now(ThreadBufferedEvent::Request(Box::new(request)));
    }

    assert!(!app.chat_widget.has_active_view());
    assert!(app.startup_pending_protected_request);
    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.set_composer_text("startup draft".to_string(), Vec::new(), Vec::new());
    let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);
    assert!(pending_startup_draft.is_some());

    for (request_id, still_pending) in [(1, true), (2, false)] {
        app.handle_app_server_event(
            &app_server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                ServerNotification::ServerRequestResolved(
                    codex_app_server_protocol::ServerRequestResolvedNotification {
                        thread_id: thread_id.to_string(),
                        request_id: AppServerRequestId::Integer(request_id),
                    },
                ),
            )),
        )
        .await;

        assert_eq!(app.startup_pending_protected_request, still_pending);
        app.chat_widget
            .restore_startup_draft_when_ready(&mut pending_startup_draft);
        assert_eq!(pending_startup_draft.is_some(), still_pending);
    }

    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "x\nstartup draft"
    );
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn later_thread_approval_preserves_input_after_startup_boundary_ends() -> Result<()> {
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;

    assert!(!app.startup_protected_input_boundary);
    app.chat_widget
        .apply_external_edit("keep this draft".to_string());
    let approval_request =
        exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None);
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&approval_request);
    app.enqueue_thread_request(thread_id, approval_request)
        .await?;
    let approval_event = app
        .pop_active_thread_event()
        .expect("approval should be queued on the active thread");
    assert!(!app.chat_widget.has_active_view());

    app.handle_active_thread_event(&mut tui, &mut app_server, approval_event)
        .await?;

    assert!(app.chat_widget.has_active_view());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    assert!(tui.terminal.viewport_area.is_empty());
    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(event, AppEvent::SubmitThreadOp { .. }),
            "a later protected request must not consume existing input: {event:?}"
        );
    }
    while let Ok(op) = op_rx.try_recv() {
        assert!(
            !matches!(op, Op::ExecApproval { .. } | Op::UserInputAnswer { .. }),
            "a later protected request must not submit an answer: {op:?}"
        );
    }

    app_server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unattended_modals_survive_unfinished_terminal_input() -> Result<()> {
    use std::os::fd::FromRawFd;
    use std::process::Command;
    use std::process::Stdio;

    // Isolate crossterm's global parser and give its input poll a real terminal, as in
    // tui_startup_tests. No key is delivered to the app before the approval.
    if std::env::var_os("CODEX_UNATTENDED_MODALS_PTY").is_none() {
        let mut master = -1;
        let mut slave = -1;
        // Safety: openpty initializes both file descriptors on success.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0,
        );
        // Safety: openpty transferred ownership of these descriptors.
        let _master = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "app::tests::startup::unattended_modals_survive_unfinished_terminal_input",
                "--nocapture",
            ])
            .env("CODEX_UNATTENDED_MODALS_PTY", "1")
            .stdin(Stdio::from(slave))
            .output()?;
        assert!(
            output.status.success(),
            "PTY child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.startup_protected_input_boundary = true;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;
    while app_event_rx.try_recv().is_ok() {}
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    // A rewind must not advertise an editable prompt while typeahead is still draining.
    crossterm::event::buffer_input(b"\x1b[200~unfinished")?;
    let transition = ThreadTransition::PromptReverted(thread_id);
    app.finish_thread_input_drain(&mut tui, transition);
    assert!(!app.can_read_terminal_after_thread_switch(&tui, &app_event_rx));
    assert!(
        !std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::InsertHistoryCell(_))),
        "premature rewind notice"
    );
    crossterm::event::buffer_input(b"\x1b[201~\r")?;
    app.finish_thread_input_drain(&mut tui, transition);
    assert!(
        std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::InsertHistoryCell(_))),
        "missing rewind notice"
    );
    assert!(app.can_read_terminal_after_thread_switch(&tui, &app_event_rx));

    crossterm::event::buffer_input(b"\x1b]10;")?;
    let request = exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None);
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&request);
    app.enqueue_thread_request(thread_id, request).await?;
    let event = app.pop_active_thread_event().expect("queued event");
    app.handle_active_thread_event(&mut tui, &mut app_server, event)
        .await?;
    assert!(app.chat_widget.has_active_modal());

    // A separate tracked request may resolve while the visible approval's input is quarantined.
    let mut other = exec_approval_request(
        ThreadId::new(),
        "turn-2",
        "call-2",
        /*approval_id*/ None,
    );
    let ServerRequest::CommandExecutionRequestApproval { request_id, params } = &mut other else {
        unreachable!("exec approval helper returns an exec approval");
    };
    *request_id = AppServerRequestId::Integer(2);
    let resolved = codex_app_server_protocol::ServerRequestResolvedNotification {
        thread_id: params.thread_id.clone(),
        request_id: request_id.clone(),
    };
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&other);
    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::ServerRequestResolved(resolved),
        )),
    )
    .await;

    // Action keys inside the unfinished sequence and immediately after its terminator are
    // still typeahead. Even the first decoded key must retry the drain, not accept the prompt.
    crossterm::event::buffer_input(b"1y\r\x1b\\y\r")?;
    let crossterm::event::Event::Key(key) = crossterm::event::read()? else {
        panic!("expected queued approval shortcut");
    };
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
        .await?;
    assert!(app.chat_widget.has_active_modal());
    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(event, AppEvent::SubmitThreadOp { .. }),
            "typeahead answered unattended approval: {event:?}"
        );
    }

    let snapshot = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot();
    // After the drain has settled a fresh explicit decision works normally.
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
    )
    .await?;
    assert!(!app.chat_widget.has_active_modal());

    app.startup_protected_input_boundary = false;
    // Denying permissions can expose another approval. The old prompt's input
    // must not approve that command, even if the next draw wins the race.
    app.chat_widget
        .push_approval_request(ApprovalRequest::Permissions(PermissionsApprovalRequest {
            thread_id,
            thread_label: None,
            request_id: AppServerRequestId::Integer(3),
            environment_id: None,
            reason: None,
            permissions: Default::default(),
        }));
    app.chat_widget.handle_server_request(
        exec_approval_request(thread_id, "turn-1", "next", /*approval_id*/ None),
        /*replay_kind*/ None,
    );
    let esc = TuiEvent::Key(KeyCode::Esc.into());
    app.handle_tui_event(&mut tui, &mut app_server, esc).await?;
    crossterm::event::buffer_input(b"y")?;
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
        .await?;
    assert!(!crossterm::event::poll(std::time::Duration::ZERO)?);
    let repeat = KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat);
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(repeat))
        .await?;
    assert!(app.chat_widget.has_active_modal());
    let accept = TuiEvent::Key(KeyCode::Char('y').into());
    app.handle_tui_event(&mut tui, &mut app_server, accept)
        .await?;
    assert!(!app.chat_widget.has_active_modal());

    // Replay the cached request with the startup boundary already ended.
    while app_event_rx.try_recv().is_ok() {}
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    tui.set_owned_screen(/*owned*/ true)?;
    crossterm::event::buffer_input(b"\rya")?;
    app.render_thread_snapshot(
        &mut tui,
        &mut app_server,
        thread_id,
        snapshot,
        /*resume_restored_queue*/ false,
    )
    .await?;
    assert!(app.chat_widget.has_active_modal());
    let before = tui.terminal.previous_buffer().clone();
    let cursor = tui.terminal.last_known_cursor_pos;
    loop {
        app.render_startup_frame(&mut tui, &app_event_rx)?;
        assert_eq!(tui.terminal.previous_buffer(), &before);
        assert_eq!(tui.terminal.last_known_cursor_pos, cursor);
        let event = app_event_rx.try_recv()?;
        let finished = matches!(event, AppEvent::ThreadReplayFinished(id) if id == thread_id);
        boxed_future!(app.handle_event(&mut tui, &mut app_server, event)).await?;
        if finished {
            break;
        }
    }
    assert!(crossterm::event::poll(std::time::Duration::ZERO)?);
    app.render_startup_frame(&mut tui, &app_event_rx)?;
    assert!(buffer_text(tui.terminal.previous_buffer()).contains("echo hello"));
    assert!(!crossterm::event::poll(std::time::Duration::ZERO)?);
    tui.set_owned_screen(/*owned*/ false)?;

    // A retained editor can already own a different modal when selection changes.
    let mut previous_view = app.chat_widget.view_id().clone();
    assert!(app.chat_widget.has_active_modal());
    let id = ThreadId::new();
    let destination = app.thread_view_key(id);
    let mut widget = super::view_routing_tests::widget(&app, &mut tui);
    widget.handle_thread_session(test_thread_session(id, test_path_buf("/tmp/project")));
    let request = exec_approval_request(id, "new-turn", "new-call", /*approval_id*/ None);
    let ledger = &mut app.threads.pending_app_server_requests;
    ledger.note_server_request(&request);
    widget.handle_server_request(request.clone(), /*replay_kind*/ None);
    app.insert_attached_widget(destination, widget, app.task_root);
    assert!(app.thread_views.switch(destination).is_some());
    app.startup_protected_input_boundary = false;
    crossterm::event::buffer_input(b"y")?;
    app.protect_new_view_input(&mut previous_view, &mut tui, &app_event_rx)?;
    assert!(app.chat_widget.has_active_modal());
    assert!(!crossterm::event::poll(std::time::Duration::ZERO)?);
    let ledger = &app.threads.pending_app_server_requests;
    assert!(ledger.contains_server_request(&request));

    // Overview can open before the first real input, and survives a server reconnect.
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.startup_protected_input_boundary = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
    };
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        super::disconnect::serve_reconnect_requests(
            tokio_tungstenite::accept_async(stream).await?,
            |request| {
                std::future::ready(Some(match request.method.as_str() {
                    "thread/list" | "thread/loaded/list" => {
                        serde_json::json!({"result": {"data": [], "nextCursor": null}})
                    }
                    method => panic!("unexpected overview reconnect request: {method}"),
                }))
            },
        )
        .await
    });
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    crossterm::event::buffer_input(b"\x1b]10;")?;
    app.render_startup_frame(&mut tui, &app_event_rx)?;
    assert!(app.begin_reconnect());
    let connected = app.prepare_reconnect(&app_server).await?;
    app.finish_reconnect(
        &mut tui,
        &mut app_server,
        &mut app_event_rx,
        connected,
        CODEX_CLI_VERSION,
    )
    .await?;

    crossterm::event::buffer_input(b"1n\r\x1b\\n\r")?;
    let crossterm::event::Event::Key(key) = crossterm::event::read()? else {
        panic!("expected queued overview shortcut");
    };
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
        .await?;
    assert!(
        !std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::NewAgentsOverviewSession { .. })),
        "typeahead created a task in restored Overview"
    );
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
    )
    .await?;
    assert!(
        std::iter::from_fn(|| app_event_rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::NewAgentsOverviewSession { .. })),
        "fresh Overview shortcut should create a task"
    );
    app_server.shutdown().await?;
    server.await??;
    Ok(())
}

#[tokio::test]
async fn auto_declined_mcp_elicitations_do_not_leave_startup_quarantine_armed() {
    for replay in [false, true] {
        for elicitation in [
            McpServerElicitationRequest::Url {
                meta: None,
                message: "Review the payment details to continue.".to_string(),
                url: "http://payments.example/checkout/123".to_string(),
                elicitation_id: "payment-123".to_string(),
            },
            McpServerElicitationRequest::OpenAiForm {
                meta: None,
                message: "Choose a report.".to_string(),
                requested_schema: serde_json::json!({}),
            },
        ] {
            let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
            app.startup_protected_input_boundary = true;
            let thread_id = ThreadId::new();
            let request = ServerRequest::McpServerElicitationRequest {
                request_id: AppServerRequestId::Integer(10),
                params: McpServerElicitationRequestParams {
                    environment_id: None,
                    thread_id: thread_id.to_string(),
                    turn_id: Some("turn-auth".to_string()),
                    server_name: "payments".to_string(),
                    request: elicitation,
                },
            };
            let _ = app
                .threads
                .pending_app_server_requests
                .note_server_request(&request);
            let event = ThreadBufferedEvent::Request(Box::new(request));
            if replay {
                app.handle_thread_event_replay(event);
            } else {
                app.handle_thread_event_now(event);
            }

            assert!(!app.chat_widget.has_active_view());
            assert!(!app.startup_pending_protected_request);
            assert_matches!(
                app_event_rx.try_recv(),
                Ok(AppEvent::SubmitThreadOp {
                    thread_id: op_thread_id,
                    op: Op::ResolveElicitation {
                        server_name,
                        request_id: AppServerRequestId::Integer(10),
                        decision: codex_app_server_protocol::McpServerElicitationAction::Decline,
                        content: None,
                        meta: None,
                    },
                }) if op_thread_id == thread_id && server_name == "payments"
            );
        }
    }
}

#[tokio::test]
async fn startup_draft_handoff_protects_delayed_question_until_resolved() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;

    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);

    let mut request = request_user_input_request(thread_id, "turn-1", "call-1");
    let request_id = request.id().clone();
    let ServerRequest::ToolRequestUserInput { params, .. } = &mut request else {
        panic!("expected a user input request");
    };
    params.questions.push(ToolRequestUserInputQuestion {
        id: "choice".to_string(),
        header: "Pick one".to_string(),
        question: "Choose an option.".to_string(),
        is_other: false,
        is_secret: false,
        options: Some(vec![ToolRequestUserInputOption {
            label: "First".to_string(),
            description: "First option".to_string(),
        }]),
    });
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&request);
    app.enqueue_thread_request(thread_id, request).await?;
    let event = app
        .pop_active_thread_event()
        .expect("user input request should be queued on the active thread");

    assert!(!app.chat_widget.has_active_view());
    app.handle_thread_event_now(event);

    assert!(!app.chat_widget.has_active_view());
    assert!(app.chat_widget.has_pending_protected_request());
    app.chat_widget.dismiss_app_server_request(
        &crate::app::app_server_requests::ResolvedAppServerRequest::UserInput { request_id },
    );
    assert!(!app.chat_widget.has_pending_protected_request());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "x");
    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(
                event,
                AppEvent::SubmitThreadOp {
                    op: Op::UserInputAnswer { .. },
                    ..
                }
            ),
            "dismissing the delayed question must not submit an answer: {event:?}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn fresh_startup_thread_drains_buffered_approval_before_draft_handoff() -> Result<()> {
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    app.pending_startup_thread_start = true;
    assert!(!app.ready_for_migration_hint());
    let thread_id = ThreadId::new();
    let approval_request =
        exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None);
    let _ = app
        .threads
        .pending_app_server_requests
        .note_server_request(&approval_request);
    app.startup_events
        .push_back(ThreadBufferedEvent::Request(Box::new(approval_request)));

    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.set_composer_text("inspect @src".to_string(), Vec::new(), Vec::new());
    let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
    let mut waiting_for_initial_session_configured =
        App::should_wait_for_initial_session(&SessionSelection::StartFresh);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let backend_id = app_server.backend_id();

    let control = Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::StartupThreadStarted {
            backend_id,
            cloud_environment: None,
            result: Ok(AppServerStartedThread {
                session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
                turns: Vec::new(),
                blocks_direct_input: false,
                task_tools_available: false,
            }),
        },
    ))
    .await?;

    assert!(matches!(control, AppRunControl::Continue));
    assert!(app.has_queued_thread_events());
    assert!(!app.chat_widget.has_active_view());

    if App::should_stop_waiting_for_initial_session(
        waiting_for_initial_session_configured,
        app.root_thread_id(),
    ) {
        waiting_for_initial_session_configured = false;
        app.drain_active_thread_events(&mut tui).await?;
    }

    assert!(!waiting_for_initial_session_configured);
    assert!(app.ready_for_migration_hint());
    assert!(app.chat_widget.has_active_view());
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);
    assert_eq!(
        pending_startup_draft
            .as_ref()
            .map(|draft| draft.text.as_str()),
        Some("inspect @src")
    );
    assert!(app.chat_widget.composer_is_empty());
    while let Ok(op) = op_rx.try_recv() {
        assert!(
            !matches!(op, Op::ExecApproval { .. } | Op::UserInputAnswer { .. }),
            "showing a protected startup approval must not answer it: {op:?}"
        );
    }

    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(
                event,
                AppEvent::StartFileSearch(_) | AppEvent::SubmitThreadOp { .. }
            ),
            "fresh startup approval must own input before draft side effects: {event:?}"
        );
    }

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn queued_startup_app_event_owns_protected_view_before_draft_restore() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    while app_event_rx.try_recv().is_ok() {}

    let (mut startup_pane, _startup_app_event_rx) = startup_bottom_pane();
    startup_pane.set_composer_text("inspect @src".to_string(), Vec::new(), Vec::new());
    let mut pending_startup_draft = Some(startup_pane.composer_draft_snapshot());
    app.app_event_tx.send(AppEvent::OpenApprovalsPopup);

    if app_event_rx.is_empty() {
        app.chat_widget
            .restore_startup_draft_when_ready(&mut pending_startup_draft);
    }
    assert!(pending_startup_draft.is_some());
    assert!(app.chat_widget.composer_is_empty());

    let event = app_event_rx
        .try_recv()
        .expect("protected startup app event should be queued");
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    assert!(!app.chat_widget.has_active_view());
    let control = Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;

    assert!(matches!(control, AppRunControl::Continue));
    assert!(app.chat_widget.has_active_view());
    app.chat_widget
        .restore_startup_draft_when_ready(&mut pending_startup_draft);
    assert_eq!(
        pending_startup_draft
            .as_ref()
            .map(|draft| draft.text.as_str()),
        Some("inspect @src")
    );
    assert!(app.chat_widget.composer_is_empty());

    while let Ok(event) = app_event_rx.try_recv() {
        assert!(
            !matches!(event, AppEvent::StartFileSearch(_)),
            "protected startup app event must own input before draft side effects: {event:?}"
        );
    }

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn known_thread_started_preserves_session_without_reading_unmaterialized_rollout() {
    use futures::FutureExt as _;

    let mut app = make_test_app().await;
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, temp_dir.path().to_path_buf());
    app.bind_task_root(thread_id);
    app.threads.thread_event_channels.insert(
        thread_id,
        ThreadEventChannel::new_with_session(
            THREAD_EVENT_CHANNEL_CAPACITY,
            session.clone(),
            Vec::new(),
        ),
    );
    let notification = ThreadStartedNotification {
        thread: Thread {
            originator: None,
            environments: None,
            id: thread_id.to_string(),
            extra: None,
            session_id: thread_id.to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::new(),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: "notification-provider".to_string(),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 2,
            recency_at: Some(2),
            status: codex_app_server_protocol::ThreadStatus::Idle,
            path: Some(temp_dir.path().join("not-yet-materialized.jsonl")),
            cwd: session.cwd.clone().into(),
            cli_version: "0.0.0".to_string(),
            source: codex_app_server_protocol::SessionSource::Unknown,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: Some("Robie".to_string()),
            agent_role: Some("explorer".to_string()),
            git_info: None,
            name: Some("notification title".to_string()),
            turns: Vec::new(),
        },
    };

    tokio::task::unconstrained(app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadStarted(notification.clone()),
    ))
    .now_or_never()
    .expect("known sessions must not wait for rollout reads")
    .expect("thread notification should be routed");

    let store = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await;
    assert_eq!(store.session, Some(session));
    let Some(ThreadBufferedEvent::Notification(buffered)) = store.buffer.back() else {
        panic!("thread started notification should remain buffered");
    };
    let ServerNotification::ThreadStarted(buffered) = buffered.as_ref() else {
        panic!("buffered notification should be thread started");
    };
    assert_eq!(buffered, &notification);
    drop(store);
    assert_eq!(
        app.agents().get(&thread_id),
        Some(&AgentPickerThreadEntry {
            agent_nickname: Some("Robie".to_string()),
            agent_role: Some("explorer".to_string()),
            agent_path: None,
            is_running: false,
            is_closed: false,
        })
    );
}

#[tokio::test]
async fn startup_thread_started_submits_queued_startup_input() {
    let (mut app, mut events, mut op_rx) = make_test_app_with_channels().await;
    set_chatgpt_auth(&mut app.chat_widget);
    let model = "unlisted-model";
    app.harness_overrides.model = Some(model.into());
    app.pending_startup_thread_start = true;
    app.chat_widget
        .set_queue_submissions_until_session_configured(/*queue*/ true);
    app.chat_widget
        .apply_external_edit("queued before startup completes".to_string());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["queued before startup completes".to_string()]
    );

    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await
    .expect("embedded app server");
    let mut session = test_thread_session(ThreadId::new(), test_path_buf("/tmp/project"));
    session.model = model.into();
    session.model_provider_id = "openai".into();
    app.handle_startup_thread_started(
        &mut app_server,
        Ok(AppServerStartedThread {
            session,
            turns: Vec::new(),
            blocks_direct_input: false,
            task_tools_available: false,
        }),
    )
    .await
    .expect("startup thread should attach");

    let warnings: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) if !cell.warning_entries().is_empty() => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 80)))
            }
            _ => None,
        })
        .collect();
    insta::assert_snapshot!(warnings.join("\n"), @r"
    ⚠ Your ChatGPT model list doesn't include `unlisted-model`. Check the spelling
      or use /model to choose another model.
    ");
    assert_eq!(app.chat_widget.current_model(), model);
    match next_user_turn_op(&mut op_rx) {
        Op::UserTurn { items, .. } => assert_eq!(
            items,
            vec![UserInput::Text {
                text: "queued before startup completes".to_string(),
                text_elements: Vec::new(),
            }]
        ),
        other => panic!("expected queued startup input submission, got {other:?}"),
    }
}

#[tokio::test]
async fn fresh_startup_notice_follows_session_attachment() {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    set_chatgpt_auth(&mut app.chat_widget);
    Arc::make_mut(&mut app.model_catalog).clear_models(/*except_provider*/ None);
    let mut session = test_thread_session(ThreadId::new(), test_path_buf("/tmp/project"));
    session.model = "accepted-model".into();
    session.model_provider_id = "openai".into();
    app.harness_overrides.model = Some(session.model.clone());
    app.pending_startup_thread_start = true;
    app.pending_server_version_notice =
        Some(crate::status::remote_connection::ServerVersionNotice {
            message: "Older server notice".to_string(),
            offer_update: false,
        });
    assert!(events.try_recv().is_err());

    let mut app_server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
        .await
        .expect("embedded app server");
    app.handle_startup_thread_started(
        &mut app_server,
        Ok(AppServerStartedThread {
            session,
            turns: Vec::new(),
            blocks_direct_input: false,
            task_tools_available: false,
        }),
    )
    .await
    .expect("startup thread should attach");

    let cells = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(cells.len() > 1, "session history should precede the notice");
    assert!(
        cells[..cells.len() - 1]
            .iter()
            .all(|cell| cell.warning_entries().is_empty())
    );
    insta::assert_snapshot!(lines_to_single_string(&cells.last().unwrap().transcript_lines(/*width*/ 80)), @"⚠ Older server notice");
    assert_eq!(app.pending_server_version_notice, None);
}

#[tokio::test]
async fn remote_overview_startup_hides_disabled_older_server_notice() -> Result<()> {
    let mut app = make_test_app().await;
    app.local_settings.tui.show_server_version_notice = false;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: endpoint.clone(),
    };
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        super::disconnect::serve_reconnect_requests(
            tokio_tungstenite::accept_async(stream).await?,
            |_request| std::future::ready(None),
        )
        .await
    });
    let session = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        crate::connect_remote_app_server(endpoint).await?,
        ThreadParamsMode::Remote,
    );

    assert!(crate::app::safety_recourse::supports_server(&session));
    assert_eq!(
        app.initialize_server_version_notice("2.1.0", session.server_version()),
        None
    );
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(!rendered.contains("Service v"));
    app.chat_widget.remote_connection =
        crate::status::remote_connection::remote_connection_status_value(
            &app.app_server_target,
            session.server_version(),
        );
    assert_eq!(
        app.chat_widget
            .remote_connection
            .as_ref()
            .expect("remote status")
            .version
            .as_deref(),
        Some("v2.0.0")
    );
    app.local_settings.tui.show_server_version_notice = true;
    app.refresh_server_version_overview_notice("2.1.0");
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(rendered.contains("Service v2.0.0 < Codex CLI v2.1.0"));
    app.pending_server_version_notice =
        Some(crate::status::remote_connection::ServerVersionNotice {
            message: "Older service".to_string(),
            offer_update: false,
        });
    app.reconnect.seen_version_notice = Some("old-key".to_string());
    app.local_settings.tui.show_server_version_notice = false;
    app.refresh_server_version_overview_notice("2.1.0");
    assert_eq!(app.pending_server_version_notice, None);
    assert_eq!(app.reconnect.seen_version_notice, None);
    assert_eq!(
        app.agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .server_version_notice,
        None
    );
    session.shutdown().await?;
    server.await??;
    Ok(())
}

#[tokio::test]
async fn startup_thread_started_discards_another_threads_buffered_events() {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.pending_startup_thread_start = true;
    let other_thread_id = ThreadId::new();
    let notification =
        ServerNotification::McpServerStatusUpdated(McpServerStatusUpdatedNotification {
            environment_id: None,
            thread_id: Some(other_thread_id.to_string()),
            name: "other".to_string(),
            status: McpServerStartupState::Starting,
            duration_ms: None,
            error: None,
            failure_reason: None,
        });
    app.startup_events
        .push_back(ThreadBufferedEvent::Notification(Box::new(notification)));

    let request = ServerRequest::CommandExecutionRequestApproval {
        request_id: AppServerRequestId::Integer(1),
        params: CommandExecutionRequestApprovalParams {
            kind: Default::default(),
            thread_id: other_thread_id.to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "item-1".to_string(),
            started_at_ms: 0,
            approval_id: None,
            environment_id: None,
            reason: None,
            network_approval_context: None,
            command: None,
            cwd: None,
            command_actions: None,
            additional_permissions: None,
            proposed_execpolicy_amendment: None,
            proposed_network_policy_amendments: None,
            available_decisions: None,
        },
    };
    app.threads
        .pending_app_server_requests
        .note_server_request(&request);
    app.startup_events
        .push_back(ThreadBufferedEvent::Request(Box::new(request)));

    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await
    .expect("embedded app server");
    let thread_id = ThreadId::new();
    app.handle_startup_thread_started(
        &mut app_server,
        Ok(AppServerStartedThread {
            session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
            turns: Vec::new(),
            blocks_direct_input: false,
            task_tools_available: false,
        }),
    )
    .await
    .expect("startup thread should attach");

    assert!(app.startup_events.is_empty());
    assert!(!app.has_queued_thread_events());
}

#[tokio::test]
async fn startup_thread_started_does_not_replay_resolved_approval() -> Result<()> {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.pending_startup_thread_start = true;
    let app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let thread_id = ThreadId::new();
    let request = exec_approval_request(thread_id, "turn-1", "item-1", /*approval_id*/ None);
    let request_id = request.id().clone();

    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerRequest(Box::new(request.clone())),
    )
    .await;
    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::ServerRequestResolved(
                codex_app_server_protocol::ServerRequestResolvedNotification {
                    thread_id: thread_id.to_string(),
                    request_id,
                },
            ),
        )),
    )
    .await;

    let mut app_server = app_server;
    app.handle_startup_thread_started(
        &mut app_server,
        Ok(AppServerStartedThread {
            session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
            turns: Vec::new(),
            blocks_direct_input: false,
            task_tools_available: false,
        }),
    )
    .await?;

    assert!(
        !app.threads
            .pending_app_server_requests
            .contains_server_request(&request)
    );
    Ok(())
}

#[tokio::test]
async fn subagent_approval_respects_root_ownership() -> Result<()> {
    check_subagent_approval_routing(ApprovalRouting::OwnedApprovalFirst).await?;
    check_subagent_approval_routing(ApprovalRouting::OwnedAfterMcp).await?;
    check_subagent_approval_routing(ApprovalRouting::ForeignAfterMcp).await
}

enum ApprovalRouting {
    OwnedApprovalFirst,
    OwnedAfterMcp,
    ForeignAfterMcp,
}

async fn check_subagent_approval_routing(routing: ApprovalRouting) -> Result<()> {
    let owned_parent = !matches!(&routing, ApprovalRouting::ForeignAfterMcp);
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = codex_state::SqliteConfig::new_for_testing(codex_home.path().abs());
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let parent = app_server.start_thread(&app.config).await?;
    let parent_thread_id = if owned_parent {
        parent.session.thread_id
    } else {
        app_server
            .start_thread(&app.config)
            .await?
            .session
            .thread_id
    };
    app.enqueue_primary_thread_session(parent.session, parent.turns)
        .await?;
    let child_thread_id = ThreadId::from_string(
        &create_fake_parented_rollout_with_source(
            codex_home.path(),
            "2026-01-01T00-00-01",
            "2026-01-01T00:00:01Z",
            "child task",
            Some(app.config.model_provider_id.as_str()),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            }),
            parent_thread_id.into(),
            parent_thread_id,
        )
        .expect("create child rollout"),
    )?;
    app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            child_thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let request = exec_approval_request(
        child_thread_id,
        "turn-1",
        "item-1",
        /*approval_id*/ None,
    );

    if matches!(&routing, ApprovalRouting::ForeignAfterMcp) {
        send_failed_mcp_startup(&mut app, &app_server, parent_thread_id).await;
    }
    if !matches!(&routing, ApprovalRouting::OwnedApprovalFirst) {
        send_failed_mcp_startup(&mut app, &app_server, child_thread_id).await;
        let has_channel = app
            .threads
            .thread_event_channels
            .contains_key(&child_thread_id);
        assert_eq!(has_channel, owned_parent);
    }

    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerRequest(Box::new(request.clone())),
    )
    .await;

    let requests = &app.threads.pending_app_server_requests;
    assert_eq!(requests.contains_server_request(&request), owned_parent);
    assert_eq!(app.chat_widget.has_active_view(), owned_parent);
    if !owned_parent {
        let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
        let approval = popup
            .lines()
            .find(|line| line.contains("Would you like to run"));
        insta::assert_snapshot!(approval.unwrap_or_default(), @"");
    }
    Ok(())
}

pub(super) async fn send_failed_mcp_startup(
    app: &mut App,
    app_server: &AppServerSession,
    thread_id: ThreadId,
) {
    app.handle_app_server_event(
        app_server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::McpServerStatusUpdated(McpServerStatusUpdatedNotification {
                environment_id: None,
                thread_id: Some(thread_id.to_string()),
                name: "fixture".to_string(),
                status: McpServerStartupState::Failed,
                duration_ms: None,
                error: Some("fixture failed".to_string()),
                failure_reason: None,
            }),
        )),
    )
    .await;
}

#[tokio::test]
async fn startup_thread_start_failure_returns_error() {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    app.pending_startup_thread_start = true;
    let mut tui = crate::tui::test_support::make_test_tui().expect("test tui");
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::StartupWarningsCell::new(vec![
            "Skill manifest is invalid.".to_string(),
        ])),
    );

    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await
    .expect("embedded app server");
    let err = app
        .handle_startup_thread_started(&mut app_server, Err(color_eyre::eyre::eyre!("boom")))
        .await
        .expect_err("startup thread failure should exit instead of leaving chat unconfigured");

    insta::assert_snapshot!(err.to_string(), @"
    Failed to start a fresh session through the app server: boom

    Startup warnings:
    Skill manifest is invalid.
    ");
    assert!(!app.pending_startup_thread_start);
    assert_eq!(app.root_thread_id(), None);
}

#[test]
fn stale_startup_thread_started_removes_local_routing_state() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()?
        .block_on(async {
            let mut app = make_test_app().await;
            let mut app_server =
                crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
            let primary_thread_id = ThreadId::new();
            let stale_thread_id = ThreadId::new();
            app.bind_task_root(primary_thread_id);
            app.threads.thread_event_channels.insert(
                primary_thread_id,
                ThreadEventChannel::new(THREAD_EVENT_CHANNEL_CAPACITY),
            );
            app.activate_thread_channel(primary_thread_id).await;
            app.threads.thread_event_channels.insert(
                stale_thread_id,
                ThreadEventChannel::new(THREAD_EVENT_CHANNEL_CAPACITY),
            );
            app.agents_mut().upsert(
                stale_thread_id,
                /*agent_nickname*/ None,
                /*agent_role*/ None,
                /*is_closed*/ false,
            );
            assert!(
                app.threads
                    .thread_event_channels
                    .contains_key(&stale_thread_id)
            );
            assert!(app.agents().get(&stale_thread_id).is_some());

            app.handle_startup_thread_started(
                &mut app_server,
                Ok(AppServerStartedThread {
                    session: test_thread_session(stale_thread_id, test_path_buf("/tmp/project")),
                    turns: Vec::new(),
                    blocks_direct_input: false,
                    task_tools_available: false,
                }),
            )
            .await?;

            assert!(
                !app.threads
                    .thread_event_channels
                    .contains_key(&stale_thread_id)
            );
            assert_eq!(app.agents().get(&stale_thread_id), None);
            assert_eq!(app.active_thread_id(), Some(primary_thread_id));
            app.bind_test_backend(app_server.backend_id());
            let mut backends =
                crate::app::backend_sessions::BackendSessions::from_initial(app_server, Vec::new());
            app.release_abandoned_startup(&mut backends).await;
            let removed = &app.threads.overview.removed_threads;
            assert!(removed.contains(&stale_thread_id));
            Ok(())
        })
}

#[tokio::test]
async fn ignore_same_thread_resume_reports_noop_for_current_thread() {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, test_path_buf("/tmp/project"));
    app.configure_test_session(session.clone());
    app.threads.thread_event_channels.insert(
        thread_id,
        ThreadEventChannel::new_with_session(THREAD_EVENT_CHANNEL_CAPACITY, session, Vec::new()),
    );
    app.activate_thread_channel(thread_id).await;
    while app_event_rx.try_recv().is_ok() {}

    let ignored = app.ignore_same_thread_resume(&crate::resume_picker::SessionTarget {
        backend_id: crate::backend_id::BackendId::new(),
        path: Some(test_path_buf("/tmp/project")),
        thread_id,
        cwd: None,
        history_mode: None,
    });

    assert!(ignored);
    let cell = match app_event_rx.try_recv() {
        Ok(AppEvent::InsertHistoryCell(cell)) => cell,
        other => panic!("expected info message after same-thread resume, saw {other:?}"),
    };
    let rendered = lines_to_single_string(&cell.display_lines(/*width*/ 80));
    assert!(rendered.contains(&format!(
        "Already viewing {}.",
        test_path_display("/tmp/project")
    )));
}

#[tokio::test]
async fn ignore_same_thread_resume_allows_reattaching_displayed_inactive_thread() {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, test_path_buf("/tmp/project"));
    app.configure_test_session(session);

    let ignored = app.ignore_same_thread_resume(&crate::resume_picker::SessionTarget {
        backend_id: crate::backend_id::BackendId::new(),
        path: Some(test_path_buf("/tmp/project")),
        thread_id,
        cwd: None,
        history_mode: None,
    });

    assert!(!ignored);
    assert!(app.transcript_cells.is_empty());
}

#[tokio::test]
async fn ignore_same_thread_resume_allows_retrying_read_only_view() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, test_path_buf("/tmp/project"));
    app.configure_test_session(session.clone());
    let mut channel = ThreadEventChannel::new_with_session(
        THREAD_EVENT_CHANNEL_CAPACITY,
        session.clone(),
        Vec::new(),
    );
    channel.mark_external_writer();
    app.threads.thread_event_channels.insert(thread_id, channel);
    app.activate_thread_channel(thread_id).await;

    assert!(
        !app.ignore_same_thread_resume(&crate::resume_picker::SessionTarget {
            backend_id: crate::backend_id::BackendId::new(),
            path: Some(test_path_buf("/tmp/project")),
            thread_id,
            cwd: None,
            history_mode: None,
        })
    );
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.render_thread_snapshot(
        &mut tui,
        &mut app_server,
        thread_id,
        ThreadEventSnapshot {
            delegated_turns: Vec::new(),
            session: Some(session),
            turns: vec![test_turn("running", TurnStatus::InProgress, Vec::new())],
            events: Vec::new(),
            active_reasoning_item: None,
            input_state: None,
        },
        /*resume_restored_queue*/ false,
    )
    .await?;
    assert!(app.chat_widget.is_external_writer_view());
    assert!(!app.chat_widget.is_task_running_for_test());
    Ok(())
}

#[tokio::test]
async fn read_only_startup_keeps_initial_prompt_as_draft() -> Result<()> {
    for provider_unavailable in [false, true] {
        let (mut app, mut events, _operations) = make_test_app_with_channels().await;
        let thread_id = ThreadId::new();
        let prompt = "Continue after the other app closes";
        set_test_initial_prompt(&mut app, prompt.to_string());
        if provider_unavailable {
            app.chat_widget.show_provider_error(
                codex_app_server_protocol::ModelProviderError::ModelProviderNotConfigured {
                    model_provider: "missing".into(),
                },
                /*rejected_message_id*/ None,
            );
        } else {
            app.chat_widget.show_external_writer_thread();
        }
        app.enqueue_primary_thread_session(
            test_thread_session(thread_id, test_path_buf("/tmp/project")),
            Vec::new(),
        )
        .await?;

        assert_eq!(app.chat_widget.composer_text_with_pending(), prompt);
        assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(
                event,
                AppEvent::SubmitThreadOp {
                    op: Op::UserTurn { .. },
                    ..
                } | AppEvent::CodexOp(Op::UserTurn { .. })
            )
        }));
    }
    Ok(())
}

#[tokio::test]
async fn windows_sandbox_config_refresh_uses_connected_server() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (server, requests, proxy) = start_recording_remote_app_server(&app.config).await?;
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        "[windows]\nsandbox = \"unelevated\"\n",
    )?;
    app.chat_widget.windows_sandbox_config.mode =
        Some(codex_app_server_protocol::WindowsSandboxSetupMode::Elevated);
    assert!(app.refresh_windows_sandbox_config(&server).await);
    let loaded_config = crate::windows_sandbox::WindowsSandboxConfig {
        mxc_selected: false,
        mode: Some(codex_app_server_protocol::WindowsSandboxSetupMode::Unelevated),
        requirements: Some(None),
    };
    assert_eq!(app.chat_widget.windows_sandbox_config, loaded_config);
    assert_eq!(
        recorded_params(&requests, "config/read")[0]["cwd"],
        app.config.cwd.display().to_string()
    );
    assert_eq!(
        recorded_params(&requests, "configRequirements/read").len(),
        1
    );
    proxy.abort();
    let _ = proxy.await;
    set_test_initial_prompt(&mut app, "keep this draft".to_string());
    app.chat_widget.windows_sandbox_elevated_setup_complete = true;
    while events.try_recv().is_ok() {}
    assert!(!app.refresh_windows_sandbox_config(&server).await);
    let cell = match events.try_recv()? {
        AppEvent::InsertHistoryCell(cell) => cell,
        other => panic!("expected configuration error message, got {other:?}"),
    };
    insta::assert_snapshot!(lines_to_single_string(&cell.display_lines(/*width*/ 160)), @"■ Could not read Windows sandbox configuration and requirements from the app server.");
    assert!(app.chat_widget.windows_sandbox_elevated_setup_complete);
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    assert!(app.chat_widget.initial_user_message.is_none());
    let mut recovered = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.windows_sandbox_local_server = true;
    app.chat_widget.windows_sandbox_host = WindowsSandboxHost::Local;
    while events.try_recv().is_ok() {}
    Box::pin(app.handle_event(
        &mut tui,
        &mut recovered,
        AppEvent::ResolvePermissionProfile {
            profile_id: codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY.to_string(),
        },
    ))
    .await?;
    assert_eq!(app.chat_widget.windows_sandbox_config, loaded_config);
    assert!(app.chat_widget.has_active_view());
    assert!(matches!(
        events.try_recv(),
        Ok(AppEvent::FetchPermissionProfiles { .. })
    ));
    recovered.shutdown().await?;
    server.shutdown().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum ProviderResumeRoute {
    SameThread,
    Overview,
    Picker,
}

#[tokio::test]
async fn provider_resume_keeps_history_readable_and_retries_after_configuration_restored()
-> Result<()> {
    check_provider_resume_retries(ProviderResumeRoute::SameThread).await
}

#[tokio::test]
async fn provider_resume_retries_via_overview_preserve_fresh_errors_and_drafts() -> Result<()> {
    check_provider_resume_retries(ProviderResumeRoute::Overview).await
}

#[tokio::test]
async fn provider_resume_retries_via_picker_preserve_fresh_errors_and_drafts() -> Result<()> {
    check_provider_resume_retries(ProviderResumeRoute::Picker).await
}

async fn check_provider_resume_retries(reopen_via: ProviderResumeRoute) -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    let home = app.config.codex_home.clone();
    let definition = "[model_providers.missing_provider]\nname = 'Saved provider'\nbase_url = 'http://127.0.0.1:12345/v1'\nwire_api = 'responses'\n";
    let config = "[tui]\nresume_cwd = 'current'\n";
    std::fs::write(home.join("config.toml"), config)?;
    crate::legacy_core::config::set_project_trust_level(
        home.as_path(),
        app.config.cwd.as_path(),
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(std::io::Error::other)?;
    let thread_id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Saved provider history",
            Some("missing_provider"),
            /*git_info*/ None,
        )
        .map_err(|err| color_eyre::eyre::eyre!(err.to_string()))?,
    )?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let target = crate::resume_picker::SessionTarget {
        backend_id: server.backend_id(),
        path: None,
        thread_id,
        cwd: None,
        history_mode: None,
    };
    Box::pin(app.resume_target_session(&mut tui, &mut server, target.clone())).await?;
    assert!(app.chat_widget.has_provider_error());
    assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
    let turns = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot()
        .turns;
    assert!(serde_json::to_string(&turns)?.contains("Saved provider history"));
    assert!(!app.ignore_same_thread_resume(&target));
    app.chat_widget
        .apply_external_edit("Preserved draft".into());
    for provider_configured in [false, true] {
        if !matches!(reopen_via, ProviderResumeRoute::SameThread) {
            let other_id = ThreadId::from_string(
                &app_test_support::create_fake_rollout(
                    home.as_path(),
                    "2025-01-05T13-00-00",
                    "2025-01-05T13:00:00Z",
                    "Other chat",
                    Some("openai"),
                    /*git_info*/ None,
                )
                .expect("other chat"),
            )?;
            Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, other_id)).await?;
            assert_eq!(app.chat_widget.thread_id(), Some(other_id));
            assert!(
                app.threads.input_states[&app.thread_view_key(thread_id)]
                    .provider_error
                    .is_some()
            );
        }
        let saved_definition = if provider_configured { definition } else { "" };
        std::fs::write(
            home.join("config.toml"),
            format!("model_provider = 'ollama'\n{config}{saved_definition}"),
        )?;
        match reopen_via {
            ProviderResumeRoute::Overview => {
                Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, thread_id))
                    .await?;
            }
            ProviderResumeRoute::Picker => {
                Box::pin(app.apply_resume_picker_selection(
                    &mut tui,
                    &mut server,
                    SessionSelection::Resume(target.clone()),
                ))
                .await?;
            }
            ProviderResumeRoute::SameThread => {
                Box::pin(app.resume_target_session(&mut tui, &mut server, target.clone())).await?;
            }
        }
        let input = app.chat_widget.capture_thread_input_state().unwrap();
        let expected_error = (!provider_configured).then(|| {
            codex_app_server_protocol::ModelProviderError::ModelProviderNotConfigured {
                model_provider: "missing_provider".into(),
            }
        });
        assert_eq!(input.provider_error, expected_error);
        assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "Preserved draft"
        );
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cloud_switch_wait_applies_navigation_before_polling_terminal_input() -> Result<()> {
    let (mut app, mut events, _operations) = make_test_app_with_channels().await;
    let (cloud, _commands, _server_events) =
        crate::app::agents_overview::tests::overview_session_stub(
            crate::backend_id::BackendId::new(),
            ThreadParamsMode::Cloud,
        );
    app.backend_registry.connect(&cloud);
    let tui = crate::tui::test_support::make_test_tui()?;
    while events.try_recv().is_ok() {}

    for navigation in [
        AppEvent::CycleNewConversationBackend,
        AppEvent::ChooseNewSessionCheckout { name: None },
    ] {
        assert!(app.can_read_terminal_after_thread_switch(&tui, &events));
        app.app_event_tx.send(navigation);
        assert!(!app.can_read_terminal_after_thread_switch(&tui, &events));
        assert!(events.try_recv().is_ok());
    }
    app.backend_registry.disconnect(cloud.backend_id());
    app.app_server_target = AppServerTarget::Cloud;
    app.app_event_tx.send(AppEvent::ChooseCloudEnvironment);
    assert!(!app.can_read_terminal_after_thread_switch(&tui, &events));
    Ok(())
}
