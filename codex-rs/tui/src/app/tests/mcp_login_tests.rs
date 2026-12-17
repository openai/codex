//! Regression coverage for overlapping starts, replacement attempts, and thread-scoped results.
use super::*;
use codex_app_server_protocol::McpServerOauthLoginCompletedNotification;
use codex_app_server_protocol::McpServerOauthLoginResponse;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn overlapping_mcp_login_preserves_first_start() {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    while events.try_recv().is_ok() {}
    let mut server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
        .await
        .unwrap();
    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    let thread_id = ThreadId::new();
    app.pending_mcp_login_start = Some(PendingMcpLoginStart {
        request_id: "first".into(),
        name: "enterprise".into(),
        environment_id: None,
        thread_id,
        completions: Vec::new(),
    });
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::StartMcpLogin {
            name: "typo".into(),
            environment_id: None,
            thread_id,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        app.pending_mcp_login_start.as_ref().unwrap().request_id,
        "first"
    );
    assert_snapshot!("overlapping_mcp_login", next_history_message(&mut events));
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::McpLoginStarted {
            request_id: "first".into(),
            result: Err("first start failed".into()),
        },
    )
    .await
    .unwrap();
    let snapshot = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot();
    for event in snapshot.events {
        app.handle_thread_event_replay(event);
    }
    assert!(next_history_message(&mut events).contains("first start failed"));
    assert!(app.pending_mcp_login_start.is_none());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_login_retry_suppresses_old_completion_and_late_browser_open() {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    while events.try_recv().is_ok() {}
    let mut server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
        .await
        .unwrap();
    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    let thread_id = ThreadId::new();
    app.bind_task_root(thread_id);
    app.bind_thread_view(Some(thread_id));
    app.active_mcp_login_ids = HashMap::from([
        ("old".into(), ("enterprise".into(), Some("env-a".into()))),
        (
            "early-peer".into(),
            ("enterprise".into(), Some("env-b".into())),
        ),
        (
            "late-peer".into(),
            ("enterprise".into(), Some("env-c".into())),
        ),
        ("other-login".into(), ("other".into(), None)),
    ]);
    app.pending_mcp_login_start = Some(PendingMcpLoginStart {
        request_id: "retry".into(),
        name: "enterprise".into(),
        environment_id: Some("env-a".into()),
        thread_id,
        completions: Vec::new(),
    });
    // A same-named environment's completion is buffered alongside the retry's completion.
    for (login_id, success) in [("old", false), ("new", true), ("early-peer", true)] {
        app.handle_app_server_event(
            &server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                ServerNotification::McpServerOauthLoginCompleted(
                    McpServerOauthLoginCompletedNotification {
                        name: "enterprise".into(),
                        thread_id: Some(thread_id.to_string()),
                        login_id: Some(login_id.into()),
                        success,
                        error: (!success).then(|| "Enterprise sign-in failed.".into()),
                    },
                ),
            )),
        )
        .await;
    }
    assert!(events.try_recv().is_err());
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::McpLoginStarted {
            request_id: "retry".into(),
            result: Ok(McpServerOauthLoginResponse {
                authorization_url: String::new(),
                login_id: Some("new".into()),
            }),
        },
    )
    .await
    .unwrap();
    let snapshot = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot();
    assert_eq!(snapshot.events.len(), 2);
    for event in snapshot.events {
        app.handle_thread_event_replay(event);
        assert_eq!(
            next_history_message(&mut events),
            "• Signed in to enterprise."
        );
    }
    assert!(events.try_recv().is_err());
    // A cancellation delivered after the replacement response is stale as well.
    app.handle_app_server_event(
        &server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::McpServerOauthLoginCompleted(
                McpServerOauthLoginCompletedNotification {
                    name: "enterprise".into(),
                    thread_id: Some(thread_id.to_string()),
                    login_id: Some("old".into()),
                    success: false,
                    error: Some("Enterprise sign-in failed.".into()),
                },
            ),
        )),
    )
    .await;
    assert_eq!(
        app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .snapshot()
            .events
            .len(),
        2
    );
    // Both differently named servers and same-named environments retain later completions.
    for (name, login_id, expected_events) in
        [("other", "other-login", 3), ("enterprise", "late-peer", 4)]
    {
        app.handle_app_server_event(
            &server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                ServerNotification::McpServerOauthLoginCompleted(
                    McpServerOauthLoginCompletedNotification {
                        name: name.into(),
                        thread_id: Some(thread_id.to_string()),
                        login_id: Some(login_id.into()),
                        success: true,
                        error: None,
                    },
                ),
            )),
        )
        .await;
        let snapshot = app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .snapshot();
        assert_eq!(snapshot.events.len(), expected_events);
        app.handle_thread_event_replay(snapshot.events.last().unwrap().clone());
        assert_eq!(
            next_history_message(&mut events),
            format!("• Signed in to {name}.")
        );
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_login_results_survive_thread_switch_and_session_refresh() {
    for success in [true, false] {
        let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
        while events.try_recv().is_ok() {}
        let server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
            .await
            .unwrap();
        let origin = ThreadId::new();
        app.bind_task_root(origin);
        app.bind_thread_view(Some(ThreadId::new()));
        app.active_mcp_login_ids
            .insert("login".into(), ("enterprise".into(), None));
        app.handle_app_server_event(
            &server,
            codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                ServerNotification::McpServerOauthLoginCompleted(
                    McpServerOauthLoginCompletedNotification {
                        name: "enterprise".into(),
                        thread_id: Some(origin.to_string()),
                        login_id: Some("login".into()),
                        success,
                        error: (!success).then(|| "Enterprise sign-in failed.".into()),
                    },
                ),
            )),
        )
        .await;
        assert!(events.try_recv().is_err());
        let snapshot = {
            let mut store = app.threads.thread_event_channels[&origin]
                .store
                .lock()
                .await;
            store.rebase_buffer_after_session_refresh();
            store.snapshot()
        };
        assert_eq!(snapshot.events.len(), 1);
        app.bind_thread_view(Some(origin));
        for event in snapshot.events {
            app.handle_thread_event_replay(event);
        }
        assert_snapshot!(
            format!("mcp_login_switched_thread_{success}"),
            next_history_message(&mut events)
        );
        server.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn rejected_mcp_login_retry_preserves_previous_result() {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    while events.try_recv().is_ok() {}
    let mut server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
        .await
        .unwrap();
    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    let thread_id = ThreadId::new();
    app.bind_task_root(thread_id);
    app.bind_thread_view(Some(thread_id));
    app.active_mcp_login_ids
        .insert("old".into(), ("enterprise".into(), None));
    app.pending_mcp_login_start = Some(PendingMcpLoginStart {
        request_id: "typo".into(),
        name: "typo".into(),
        environment_id: None,
        thread_id,
        completions: Vec::new(),
    });
    app.handle_app_server_event(
        &server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::McpServerOauthLoginCompleted(
                McpServerOauthLoginCompletedNotification {
                    name: "enterprise".into(),
                    thread_id: Some(thread_id.to_string()),
                    login_id: Some("old".into()),
                    success: true,
                    error: None,
                },
            ),
        )),
    )
    .await;
    // The other server's result is already retained while this start is still pending.
    assert_eq!(
        app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .snapshot()
            .events
            .len(),
        1
    );
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::McpLoginStarted {
            request_id: "typo".into(),
            result: Err("Unknown MCP server typo".into()),
        },
    )
    .await
    .unwrap();
    let snapshot = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot();
    assert_eq!(snapshot.events.len(), 2);
    for event in snapshot.events {
        app.handle_thread_event_replay(event);
    }
    let messages = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| {
            if let AppEvent::InsertHistoryCell(cell) = event {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 80)))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_snapshot!("rejected_mcp_login_retry", messages.join("\n"));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn resolved_sign_in_ignores_stale_back_and_late_reply() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.enqueue_primary_thread_session(
        test_thread_session(ThreadId::new(), test_path_buf("/tmp/project")),
        Vec::new(),
    )
    .await?;

    // Two subagents can use the same RPC ID on different connections.
    let github = ThreadId::new();
    let request_id = AppServerRequestId::Integer(9);
    for (thread_id, name) in [(ThreadId::new(), "Calendar"), (github, "GitHub")] {
        let request = ServerRequest::McpServerElicitationRequest {
            request_id: request_id.clone(),
            params: McpServerElicitationRequestParams {
                environment_id: None,
                thread_id: thread_id.to_string(),
                turn_id: None,
                server_name: "codex_apps".to_string(),
                request: McpServerElicitationRequest::Url {
                    meta: Some(serde_json::json!({
                        "_codex_apps": {"connector_auth_failure": {"is_auth_failure": true}}
                    })),
                    message: format!("Reconnect {name}."),
                    url: format!("https://chatgpt.com/apps/{name}"),
                    elicitation_id: name.to_string(),
                },
            },
        };
        app.threads
            .pending_app_server_requests
            .note_server_request(&request);
        app.enqueue_thread_request(thread_id, request).await?;
    }
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Reconnect GitHub."));

    let resolved = ServerNotification::ServerRequestResolved(
        codex_app_server_protocol::ServerRequestResolvedNotification {
            thread_id: github.to_string(),
            request_id: request_id.clone(),
        },
    );
    app.handle_app_server_event(
        &server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(resolved)),
    )
    .await;
    let remaining = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(remaining.contains("Reconnect Calendar."));
    let back = TuiEvent::Key(KeyCode::Esc.into());
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, back)).await?;
    assert_eq!(
        render_bottom_popup(&app.chat_widget, /*width*/ 80),
        remaining
    );

    // A reply queued before the notification must not produce a thread error.
    let late_reply = Op::ResolveAppSignIn {
        server_name: "codex_apps".to_string(),
        request_id,
        decision: codex_app_server_protocol::McpServerElicitationAction::Decline,
    };
    assert!(
        app.try_resolve_app_server_request(github, &late_reply)
            .await?
    );
    server.shutdown().await?;
    Ok(())
}
