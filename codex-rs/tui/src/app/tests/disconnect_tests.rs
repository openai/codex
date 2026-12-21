//! Offline editing, uncertain submissions, and stale events never consume local work.

use super::*;
use crate::app::reconnect::ReconnectPresentation;
use crate::app_server_session::ThreadParamsMode;
use crate::bottom_pane::TerminalTitleItem;
use crate::chatwidget::tests::helpers::normalize_agent_center_snapshot;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::JSONRPCRequest;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[path = "background_reconnect_tests.rs"]
mod background_reconnect;

pub(super) fn normalize_reconnect_status(popup: &str) -> String {
    let status =
        regex_lite::Regex::new(r"(?m)^[•◦] (Reconnecting to server…) \([\dhms ]+\)").unwrap();
    normalize_snapshot_paths(status.replace(popup, "• ${1} (<elapsed>)").into_owned())
}

#[tokio::test]
async fn lost_mutation_reply_preserves_work_without_resubmitting() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let id = ThreadId::new();
    app.bind_thread_view(Some(id));
    app.bind_task_root(id);
    app.configure_test_thread(id);
    app.ensure_thread_channel(id)
        .store
        .lock()
        .await
        .set_active_turn_id("finished".into());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: endpoint.clone(),
    };
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut steered_message = None;
        serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| {
            let params = request.params.unwrap();
            let message_id = params["clientUserMessageId"]
                .as_str()
                .expect("submission ID");
            if request.method == "turn/steer" {
                assert_eq!(params["expectedTurnId"], "finished");
                steered_message = Some(message_id.to_owned());
                return std::future::ready(Some(
                    json!({"error": {"code": -32600, "message": "no active turn to steer"}}),
                ));
            }
            assert_eq!(request.method, "turn/start");
            assert_eq!(steered_message.as_deref(), Some(message_id));
            std::future::ready(None)
        })
        .await
    });
    let mut session = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        crate::connect_remote_app_server(endpoint).await?,
        ThreadParamsMode::Remote,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget
        .restore_user_message_to_composer("only once".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let op = next_user_turn_op(&mut ops);
    app.chat_widget
        .set_queue_autosend_suppressed(/*suppressed*/ true);
    app.chat_widget
        .restore_user_message_to_composer("queued before disconnect".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.chat_widget
        .restore_user_message_to_composer("keep this draft".into());
    let overview = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(overview));
    app.chat_widget.show_selection_view(SelectionViewParams {
        items: vec![SelectionItem {
            name: "Stale server action".into(),
            actions: vec![Box::new(|tx| tx.send(AppEvent::CodexOp(Op::Interrupt)))],
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(matches!(
        app.handle_event(&mut tui, &mut session, AppEvent::CodexOp(op))
            .await?,
        AppRunControl::Continue
    ));
    assert!(app.reconnect.offline);
    assert!(!app.chat_widget.has_active_view());
    for key in [
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('D'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
    ] {
        assert!(matches!(
            app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
                .await?,
            AppRunControl::Continue
        ));
    }
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft!"
    );
    assert!(app.chat_widget.has_queued_follow_up_messages());
    app.chat_widget
        .set_queue_autosend_suppressed(/*suppressed*/ false);
    assert!(!app.chat_widget.maybe_send_next_queued_input());
    app.handle_event(&mut tui, &mut session, AppEvent::NewSession { name: None })
        .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(id));
    while let Ok(event) = events.try_recv() {
        app.handle_event(&mut tui, &mut session, event).await?;
    }
    let history = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        loop {
            if let Ok(text) =
                tokio::fs::read_to_string(app.config.codex_home.join("history.jsonl")).await
                && let Ok(entry) =
                    serde_json::from_str::<codex_message_history::HistoryEntry>(&text)
            {
                break entry;
            }
            tokio::time::sleep(Duration::from_millis(/*millis*/ 10)).await;
        }
    })
    .await?;
    assert_eq!(
        (history.session_id, history.text),
        (id.to_string(), "only once".into())
    );
    assert_snapshot!(
        "offline_draft",
        format!(
            "{}\n{}",
            lines_to_single_string(
                &app.transcript_cells
                    .last()
                    .unwrap()
                    .display_lines(/*width*/ 80)
            ),
            normalize_reconnect_status(&render_bottom_popup(&app.chat_widget, /*width*/ 80))
        )
    );
    let mut keymap = codex_config::types::TuiKeymap::default();
    keymap.chat.edit_queued_message = Some(codex_config::types::KeybindingsSpec::One(
        codex_config::types::KeybindingSpec("ctrl-x up".into()),
    ));
    let runtime =
        RuntimeKeymap::from_config(&keymap).map_err(|error| color_eyre::eyre::eyre!(error))?;
    app.chat_widget.apply_keymap_update(keymap, &runtime);
    app.keymap = runtime;
    for key in [
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    ] {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
            .await?;
    }
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "queued before disconnect"
    );
    assert_eq!(app.chat_widget.queued_user_message_texts(), ["only once"]);
    assert!(
        app.chat_widget
            .capture_thread_input_state()
            .is_some_and(|input| input.has_unconfirmed_messages())
    );
    let paste = "copied text ".repeat(/*n*/ 92);
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Paste(paste.clone()))
        .await?;
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        format!("queued before disconnect{paste}")
    );
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    let draft = rendered
        .split_once("› ")
        .unwrap()
        .1
        .split("\n\n")
        .next()
        .unwrap();
    assert_snapshot!("offline_expanded_paste", draft);
    assert!(ops.try_recv().is_err());
    for character in ['c', 'C', 'd', 'D'] {
        if character.eq_ignore_ascii_case(&'d') {
            app.handle_tui_event(
                &mut tui,
                &mut session,
                TuiEvent::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            )
            .await?;
        }
        assert!(matches!(
            app.handle_tui_event(
                &mut tui,
                &mut session,
                TuiEvent::Key(KeyEvent::new(
                    KeyCode::Char(character),
                    KeyModifiers::CONTROL
                ))
            )
            .await?,
            AppRunControl::Exit(ExitReason::UserRequested)
        ));
    }
    for command in ["/exit", "/quit", "/q"] {
        app.chat_widget
            .restore_user_message_to_composer(command.into());
        if command == "/q" {
            app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
                .await?;
            assert!(
                !std::iter::from_fn(|| events.try_recv().ok())
                    .any(|e| matches!(e, AppEvent::Exit(_)))
            );
            app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Down.into()))
                .await?;
        }
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
            .await?;
        let exit = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::Exit(_)))
            .expect("quit command should request exit");
        assert!(matches!(
            app.handle_event(&mut tui, &mut session, exit).await?,
            AppRunControl::Exit(ExitReason::UserRequested)
        ));
    }
    session.shutdown().await?;
    assert_eq!(
        server.await??,
        vec!["initialize", "turn/steer", "turn/start"]
    );
    Ok(())
}

#[tokio::test]
async fn disconnected_command_center_keeps_input_and_blocks_actions() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    assert!(!app.begin_reconnect(), "embedded behavior stays unchanged");
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:9")?,
    };
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::F(3).into()))
        .await?;
    app.handle_tui_event(
        &mut tui,
        &mut session,
        TuiEvent::Paste("search query".into()),
    )
    .await?;
    assert!(app.begin_reconnect());
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Paste("!".into()))
        .await?;
    let searching =
        normalize_agent_center_snapshot(render_bottom_popup(&app.chat_widget, /*width*/ 100));
    assert!(searching.contains("Search › search query!"));
    for key in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
    ] {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
            .await?;
    }
    app.handle_tui_event(
        &mut tui,
        &mut session,
        TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )
    .await?;
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            AppEvent::NewAgentsOverviewSession { .. }
                | AppEvent::NewAgentsOverviewWorktree { .. }
                | AppEvent::OpenResumePicker
                | AppEvent::ForkAgentsOverviewThread { .. }
        ))
    );
    assert!(app.chat_widget.has_active_view());
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Search ›"));
    assert_snapshot!("offline_command_center", searching);
    session.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn disconnected_config_panel_keeps_input() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget
        .restore_user_message_to_composer("/config".into());

    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    let refresh = events.try_recv()?;
    assert!(matches!(refresh, AppEvent::RefreshConfigReasoningSummary));
    assert!(app.chat_widget.has_active_view());
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:9")?,
    };
    assert!(app.begin_reconnect());
    assert!(app.chat_widget.has_active_view());

    app.handle_tui_event(
        &mut tui,
        &mut session,
        TuiEvent::Key(KeyCode::Char('/').into()),
    )
    .await?;
    app.handle_tui_event(
        &mut tui,
        &mut session,
        TuiEvent::Key(KeyCode::Char('t').into()),
    )
    .await?;
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Paste("heme".into()))
        .await?;

    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("\n  Search › theme\n"));

    assert_eq!(app.chat_widget.local_settings.tui.terminal_title, None);
    app.chat_widget
        .preview_terminal_title(vec![TerminalTitleItem::Project]);
    app.chat_widget.show_selection_view(SelectionViewParams {
        allow_input_when_disconnected: true,
        on_cancel: Some(Box::new(|tx| {
            tx.send(AppEvent::TerminalTitleSetupCancelled)
        })),
        ..SelectionViewParams::picker()
    });
    assert!(matches!(
        app.handle_tui_event(
            &mut tui,
            &mut session,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        )
        .await?,
        AppRunControl::Continue
    ));
    assert_eq!(app.chat_widget.local_settings.tui.terminal_title, None);
    assert!(matches!(
        events.try_recv(),
        Ok(AppEvent::TerminalTitleSetupCancelled)
    ));

    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    app.chat_widget
        .open_model_popup_with_presets(crate::test_support::TEST_MODEL_PRESETS.clone());
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    assert!(!app.chat_widget.has_active_view());
    assert!(events.try_recv().is_err());
    session.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn remote_disconnect_retires_voice_before_reconnecting() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let (mut session, _, proxy) =
        super::session_lifecycle_requests::start_recording_remote_app_server(&app.config).await?;
    let started = session.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.bind_test_backend(session.backend_id());
    app.backend_registry.connect(&session);
    app.claim_started_thread(&mut session, thread_id).await?;
    app.bind_thread_view(Some(thread_id));
    app.chat_widget.handle_thread_session_quiet(started.session);
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:9")?,
    };
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, thread_id);
    assert!(app.chat_widget.is_current_realtime_attempt(
        thread_id, /*attempt_id*/ 0, /*input_generation*/ 0
    ));

    let (replacement, _, _, _) = make_chatwidget_manual_with_sender().await;
    app.replace_chat_widget(replacement);
    app.bind_thread_view(/*thread_id*/ None);
    assert_eq!(app.voice_owner_thread_id(), Some(thread_id));
    proxy.abort();
    assert!(proxy.await.unwrap_err().is_cancelled());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.handle_event(
        &mut tui,
        &mut session,
        AppEvent::CodexOp(Op::RealtimeConversationStop { thread_id }),
    )
    .await?;
    assert_eq!(
        (app.voice_owner_thread_id(), app.active_thread_id()),
        (None, None)
    );
    assert_eq!(
        (
            app.reconnect.offline,
            app.chat_widget.is_current_realtime_attempt(
                thread_id, /*attempt_id*/ 0, /*input_generation*/ 0
            ),
        ),
        (true, false)
    );
    assert!(app.begin_reconnect());
    assert!(!app.chat_widget.is_current_realtime_attempt(
        thread_id, /*attempt_id*/ 0, /*input_generation*/ 0
    ));
    session.shutdown().await?;
    Ok(())
}

// Common framing/bootstrap for both transports. Returning None deliberately loses a reply.
pub(super) async fn serve_reconnect_requests<S, F>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    respond: impl FnMut(JSONRPCRequest) -> F,
) -> Result<Vec<String>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: std::future::Future<Output = Option<serde_json::Value>>,
{
    serve_reconnect_requests_with_config(
        socket,
        json!({"result": {"config": {}, "origins": {}, "layers": []}}),
        respond,
    )
    .await
}

async fn serve_reconnect_requests_with_config<S, F>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    config_read: serde_json::Value,
    mut respond: impl FnMut(JSONRPCRequest) -> F,
) -> Result<Vec<String>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: std::future::Future<Output = Option<serde_json::Value>>,
{
    let mut methods = Vec::new();
    while let Some(Ok(frame)) = socket.next().await {
        let Message::Text(text) = frame else { continue };
        let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
            continue;
        };
        methods.push(request.method.clone());
        let request_id = request.id.clone();
        if config_read.is_null() && request.method == "thread/resume" {
            // Leave less than the policy read's two-second timeout for the stalled request.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(/*secs*/ 119)).await;
            tokio::time::resume();
        }
        let response = match request.method.as_str() {
            "initialize" => Some(json!({"result": {"userAgent": "reconnect-test/2.0.0"}})),
            "account/read" => {
                Some(json!({"result": {"account": null, "requiresOpenaiAuth": false}}))
            }
            "config/read" if !methods.iter().any(|method| method == "model/list") => {
                Some(json!({"result": {"config": {}}}))
            }
            "model/list" => Some(json!({"result": {"data": [], "nextCursor": null}})),
            "collaborationMode/list" => Some(json!({"result": {"data": []}})),
            "configRequirements/read" => Some(json!({"result": {"requirements": null}})),
            "config/read" if config_read.is_null() => continue,
            "config/read" => Some(config_read.clone()),
            _ => respond(request).await,
        };
        let Some(mut response) = response else {
            socket.close(None).await?;
            break;
        };
        response["id"] = json!(request_id);
        socket
            .send(Message::Text(response.to_string().into()))
            .await?;
    }
    Ok(methods)
}

#[tokio::test]
async fn reconnect_rechecks_managed_statusline_before_resuming_a_saved_provider() -> Result<()> {
    use codex_config::types::StatusLineProviderId;
    use codex_config::types::StatusLineSelection;

    let disabled = |origin: &str| {
        json!({"result": {
            "config": {"features": {"tui_extensions_statusline": false}},
            "origins": {"features.tui_extensions_statusline": {"name": {"type": origin}}}
        }})
    };
    let unavailable = json!({"error": {"code": -32603, "message": "config unavailable"}});
    for (enabled_at_startup, config, allowed) in [
        (false, disabled("user"), false),
        (true, disabled("user"), true),
        (true, disabled("legacyManagedConfigTomlFromFile"), false),
        (true, disabled("legacyManagedConfigTomlFromMdm"), false),
        (true, unavailable, false),
        (true, serde_json::Value::Null, false),
    ] {
        let (mut app, mut events, _) = make_test_app_with_channels().await;
        let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let id = ThreadId::new();
        app.config.model = Some("gpt-test".into());
        app.bind_thread_view(Some(id));
        app.bind_task_root(id);
        app.local_settings.tui.status_line_provider =
            Some(Box::new(StatusLineSelection::Mcp(StatusLineProviderId {
                server: "fixture".into(),
                tool: "line".into(),
            })));
        app.chat_widget.local_settings.tui.status_line_provider =
            app.local_settings.tui.status_line_provider.clone();
        app.chat_widget.statusline_feature_enabled = enabled_at_startup;
        app.configure_test_thread(id);

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        app.app_server_target = AppServerTarget::Remote {
            endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
        };
        assert!(app.begin_reconnect());
        let cwd = app.config.cwd.clone();
        // Changing model providers would trigger an unrelated account config read.
        let provider = app.chat_widget.quota_provider_id().to_owned();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let thread = json!({
                "id": id, "sessionId": id, "preview": "saved", "ephemeral": false,
                "modelProvider": provider, "createdAt": 1, "updatedAt": 2,
                "status": {"type": "idle"}, "cwd": cwd, "cliVersion": "0.0.0", "source": "cli", "turns": []
            });
            serve_reconnect_requests_with_config(
                tokio_tungstenite::accept_async(stream).await?,
                config,
                |request| std::future::ready(Some(match request.method.as_str() {
                    "thread/resume" => json!({"result": {
                        "thread": thread, "model": "gpt-test", "modelProvider": provider, "cwd": cwd,
                        "approvalPolicy": "never", "approvalsReviewer": "user",
                        "sandbox": {"type": "readOnly"}, "reasoningEffort": null
                    }}),
                    "thread/read" => json!({"result": {"thread": thread}}),
                    "thread/list" | "thread/loaded/list" => json!({"result": {"data": [], "nextCursor": null}}),
                    "thread/goal/get" => json!({"result": {"goal": null}}),
                    method => panic!("unexpected reconnect request: {method}"),
                })),
            ).await
        });
        let connected = app.prepare_reconnect(&session).await?;
        crate::boxed_future!(app.finish_reconnect(
            &mut tui,
            &mut session,
            &mut events,
            connected,
            CODEX_CLI_VERSION,
        ))
        .await?;
        assert!(app.chat_widget.configured_statusline_provider().is_some());
        assert_eq!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, AppEvent::StatuslineRead(_))),
            allowed
        );
        session.shutdown().await?;
        let methods = server.await??;
        let reads = methods
            .iter()
            .filter(|method| *method == "config/read")
            .count();
        // Bootstrap always reads the catalog source. Only the status-line check is optional.
        assert_eq!(reads, 1 + usize::from(enabled_at_startup));
    }
    Ok(())
}

#[tokio::test]
async fn lost_initial_thread_reply_keeps_startup_draft_offline() -> Result<()> {
    for disconnect_first in [false, true] {
        let (mut app, _events, mut ops) = make_test_app_with_channels().await;
        app.pending_startup_thread_start = true;
        if disconnect_first {
            app.reconnect.presentation =
                ReconnectPresentation::Startup(tokio::time::Instant::now());
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?;
        app.app_server_target = AppServerTarget::Remote {
            endpoint: endpoint.clone(),
        };
        app.chat_widget
            .restore_user_message_to_composer("startup draft".into());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| {
                assert_eq!(request.method, "thread/start");
                std::future::ready(None)
            })
            .await
        });
        let mut session = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            crate::connect_remote_app_server(endpoint).await?,
            ThreadParamsMode::Remote,
        );
        let result = crate::app_server_session::start_thread_with_request_handle(
            session.request_handle(),
            &app.local_settings,
            app.config.clone(),
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
            session.thread_tool_transport(),
            crate::app_server_session::StartupLaunchChoices::default(),
        )
        .await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        if disconnect_first {
            app.handle_app_server_event(
                &session,
                AppServerEvent::Disconnected {
                    message: "connection closed".into(),
                },
            )
            .await;
        }
        let backend_id = session.backend_id();
        app.handle_event(
            &mut tui,
            &mut session,
            AppEvent::StartupThreadStarted {
                backend_id,
                result,
                cloud_environment: None,
            },
        )
        .await?;
        assert!(app.reconnect.offline);
        assert!(!app.pending_startup_thread_start);
        app.handle_tui_event(
            &mut tui,
            &mut session,
            TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        )
        .await?;
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "startup draft"
        );
        assert!(
            !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
        );
        session.shutdown().await?;
        assert_eq!(server.await??, vec!["initialize", "thread/start"]);
    }
    Ok(())
}

#[tokio::test]
async fn rejected_initial_thread_start_reconnects_and_submits_prompt_once() -> Result<()> {
    for reject_again in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.pending_startup_thread_start = true;
        app.config.model = Some("gpt-retry".into());
        app.chat_widget.initial_user_message = Some("startup prompt".into());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        app.app_server_target = AppServerTarget::Remote {
            endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
        };
        let thread_id = ThreadId::new();
        let cwd = app.config.cwd.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| {
                let cwd = cwd.clone();
                async move {
                    assert_eq!(request.method, "thread/start");
                    let params = request.params.as_ref().expect("thread/start params");
                    assert_eq!(params["model"], "gpt-retry");
                    assert_eq!(params["config"]["model_reasoning_effort"], "high");
                    if reject_again {
                        return Some(json!({"error": {
                            "code": -32600,
                            "message": "Server is draining; retry after reconnecting",
                            "data": {"reason": "serverShuttingDown"}
                        }}));
                    }
                    Some(json!({"result": {
                        "thread": {
                            "id": thread_id,
                            "sessionId": thread_id,
                            "preview": "startup prompt",
                            "ephemeral": false,
                            "modelProvider": "test-provider",
                            "createdAt": 1,
                            "updatedAt": 1,
                            "status": {"type": "idle"},
                            "cwd": cwd,
                            "cliVersion": "0.0.0",
                            "source": "cli",
                            "turns": []
                        },
                        "model": "gpt-retry",
                        "modelProvider": "test-provider",
                        "serviceTier": null,
                        "cwd": cwd,
                        "approvalPolicy": "never",
                        "approvalsReviewer": "user",
                        "sandbox": {"type": "dangerFullAccess"},
                        "reasoningEffort": "high"
                    }}))
                }
            })
            .await
        });
        let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
        // A close notification can arrive before the already received refusal is dispatched.
        app.handle_app_server_event(
            &app_server,
            AppServerEvent::Disconnected {
                message: "connection closed".into(),
            },
        )
        .await;
        app.handle_startup_thread_started(
            &mut app_server,
            Err(color_eyre::Report::new(TypedRequestError::Server {
                method: "thread/start".into(),
                source: JSONRPCErrorError {
                    code: -32600,
                    message: "not accepting new actions".into(),
                    data: Some(json!({"reason": "serverShuttingDown"})),
                },
            })),
        )
        .await?;
        assert!(app.reconnect.offline);
        assert!(app.pending_startup_thread_start);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Paste("startup draft".into()),
        )
        .await?;
        assert_snapshot!(
            "rejected_startup_reconnecting",
            normalize_reconnect_status(&render_bottom_popup(&app.chat_widget, /*width*/ 80))
        );

        let mut launch_choices = crate::app_server_session::StartupLaunchChoices::default();
        launch_choices.model = Some("gpt-retry".into());
        launch_choices.effort = Some(json!("high"));
        let connected = app.prepare_reconnect(&app_server).await?;
        app.finish_reconnect(
            &mut tui,
            &mut app_server,
            &mut events,
            connected,
            CODEX_CLI_VERSION,
        )
        .await?;

        assert!(!app.reconnect.offline);
        assert!(app.pending_startup_thread_start);
        let result = crate::app_server_session::start_thread_with_request_handle(
            app_server.request_handle(),
            &app.local_settings,
            app.config.clone(),
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
            app_server.thread_tool_transport(),
            launch_choices,
        )
        .await;
        app.handle_startup_thread_started(&mut app_server, result)
            .await?;
        assert!(!app.pending_startup_thread_start);
        if reject_again {
            assert!(app.reconnect.offline);
            assert!(app.reconnect.failed);
            assert!(
                app.chat_widget
                    .composer_text_with_pending()
                    .contains("startup prompt")
            );
        } else {
            assert_eq!(app.root_thread_id(), Some(thread_id));
            assert_snapshot!(
                "rejected_startup_reconnected",
                normalize_snapshot_paths(render_bottom_popup(&app.chat_widget, /*width*/ 80))
            );
        }
        let submitted = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::CodexOp(Op::UserTurn { items, .. }) => Some(items),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            submitted,
            if reject_again {
                Vec::new()
            } else {
                vec![vec![UserInput::Text {
                    text: "startup prompt".into(),
                    text_elements: Vec::new(),
                }]]
            }
        );
        app_server.shutdown().await?;
        let methods = server.await??;
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "thread/start")
                .count(),
            1
        );
    }
    Ok(())
}
