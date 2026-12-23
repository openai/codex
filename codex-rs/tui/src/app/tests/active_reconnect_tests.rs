//! Active recovery keeps local input and adopts live policy while reusing ordinary thread resume.

use super::*;
use crate::app::reconnect::ReconnectPresentation;
use crate::app::reconnect::reconnect;
use codex_config::types::KeybindingSpec;
use codex_config::types::KeybindingsSpec;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::net::TcpListener;

use super::disconnect::serve_reconnect_requests;

#[cfg(windows)]
#[tokio::test]
async fn disconnect_releases_pending_editor_input() {
    for state in [ExternalEditorState::Requested, ExternalEditorState::Active] {
        let (mut app, _events, _ops) = make_test_app_with_channels().await;
        app.app_server_target = AppServerTarget::Cloud;
        app.chat_widget.set_external_editor_state(state);
        assert!(app.defer_input_for_editor());
        app.begin_reconnect();
        assert!(!app.defer_input_for_editor());
        assert_eq!(
            app.chat_widget.external_editor_state(),
            ExternalEditorState::Closed
        );
    }
}

#[tokio::test]
async fn reconnect_restores_history_permissions_and_resumes_unsent_input() -> Result<()> {
    for (recovered_queue, edit_offline, resume_error_code, deferred_notice, notice_enabled) in [
        (true, false, -32603, false, false),
        (true, false, -32603, false, true),
        (false, false, -32603, false, false),
        (true, true, -32603, false, false),
        (true, false, -32600, false, false),
        (false, false, -32600, false, false),
        (true, true, -32600, false, false),
        (true, false, -32603, true, true),
    ] {
        let legacy_preset = recovered_queue && !edit_offline && resume_error_code == -32600;
        let pending_profile = !recovered_queue && resume_error_code == -32600;
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        app.local_settings.tui.show_server_version_notice = notice_enabled;
        // Reconstructed widgets should use the same hint on every test terminal.
        app.local_settings.tui.keymap.chat.edit_queued_message =
            Some(KeybindingsSpec::One(KeybindingSpec("alt-up".into())));
        let id = ThreadId::new();
        let cwd = app.config.cwd.clone();
        app.config.model = Some("gpt-test".into());
        // Avoid platform-specific path widths in the mode-preservation snapshot.
        app.local_settings.tui.status_line = Some(vec!["model-with-reasoning".into()]);
        app.config
            .permissions
            .set_permission_profile(PermissionProfile::read_only())?;
        app.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Explicit(
            AskForApproval::OnRequest,
        ));
        app.runtime_permission_profile_override =
            Some(RuntimePermissionProfileOverride::from_config(&app.config));
        app.bind_thread_view(Some(id));
        app.bind_task_root(id);
        let mut thread_session = test_thread_session(id, cwd.to_path_buf());
        thread_session.approval_policy = AskForApproval::OnRequest;
        thread_session.permission_profile = PermissionProfile::read_only();
        if legacy_preset {
            thread_session.active_permission_profile = Some(ActivePermissionProfile::read_only());
        }
        app.ensure_thread_channel(id)
            .store
            .lock()
            .await
            .set_session(thread_session.clone(), Vec::new());
        app.chat_widget.handle_thread_session(thread_session);
        app.thread_views
            .current_mut()
            .chat_widget
            .set_collaboration_mask(
                crate::collaboration_modes::plan_mask(app.model_catalog.as_ref()).unwrap(),
            );
        let cached_mode = app.chat_widget.effective_collaboration_mode().with_updates(
            Some("gpt-test".into()),
            Some(None),
            /*developer_instructions*/ None,
        );
        // A newer server can report a mode changed by another client while disconnected.
        let server_mode = (!recovered_queue).then(|| CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                developer_instructions: Some("Updated by another client".into()),
                ..cached_mode.settings.clone()
            },
        });
        let expected_mode = server_mode.clone().unwrap_or(cached_mode);
        let expected_submitted_mode = expected_mode.clone();
        assert!(!app.model_catalog.collaboration_modes.is_empty());
        if edit_offline {
            app.chat_widget
                .restore_user_message_to_composer("unacknowledged prompt".into());
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            next_user_turn_op(&mut ops);
        }
        if recovered_queue {
            app.chat_widget
                .set_queue_autosend_suppressed(/*suppressed*/ true);
            app.chat_widget
                .restore_user_message_to_composer("old queued input".into());
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
        app.chat_widget
            .restore_user_message_to_composer("kept draft".into());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?;
        app.app_server_target = AppServerTarget::Remote { endpoint };
        if notice_enabled {
            let (notice, key) = crate::status::remote_connection::pending_server_version_notice(
                &app.local_settings.tui,
                &app.app_server_target,
                app.config.features.enabled(Feature::DaemonUpdates),
                /*server_home*/ None,
                "2.1.0",
                Some("2.0.0"),
                /*last_shown*/ None,
            )
            .expect("older server should have a pending notice");
            app.reconnect.seen_version_notice = Some(key);
            if deferred_notice {
                app.pending_server_version_notice = Some(notice);
                app.update_server_version_overview_notice("2.1.0", Some("2.0.0"));
            }
        }
        let thread = json!({
            "id": id, "sessionId": id, "preview": "only once", "ephemeral": false,
            "modelProvider": "test-provider", "createdAt": 1, "updatedAt": 2,
            "status": {"type": "idle"}, "cwd": cwd, "cliVersion": "0.0.0", "source": "cli",
            "turns": [test_turn("accepted", TurnStatus::Completed, vec![ThreadItemPayload::UserMessage {
                id: "input-1".into(), client_id: None, content: vec![UserInput::Text { text: "only once".into(), text_elements: Vec::new() }],
            }])]
        });
        let server = tokio::spawn(async move {
            let mut methods = Vec::new();
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await?;
                methods.extend(serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| std::future::ready(match request.method.as_str() {
                    "thread/resume" if attempt == 0 => Some(json!({"error": {"code": resume_error_code, "message":
                        if resume_error_code == -32600 {
                            format!("thread {id} is closing; retry thread/resume after the thread is closed")
                        } else {
                            "temporarily unavailable".into()
                        }
                    }})),
                    "thread/resume" => {
                        let params = request.params.as_ref().unwrap();
                        assert_eq!(params["threadId"], id.to_string());
                        assert!(params["model"].is_null());
                        let mut result = json!({"thread": thread, "model": "gpt-test", "modelProvider": "test-provider", "cwd": cwd,
                            "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "dangerFullAccess"}, "reasoningEffort": null});
                        if let Some(mode) = &server_mode {
                            result["collaborationMode"] = json!(mode);
                        }
                        Some(json!({"result": result}))
                    }
                    "thread/read" => Some(json!({"result": {"thread": thread}})),
                    "thread/list" | "thread/loaded/list" => Some(json!({"result": {"data": [], "nextCursor": null}})),
                    "thread/goal/get" => Some(json!({"result": {"goal": null}})),
                    "turn/start" => {
                        assert!(!edit_offline);
                        let params = request.params.as_ref().unwrap();
                        assert_eq!(params["input"][0]["text"], if recovered_queue { "old queued input" } else { "fresh follow-up" });
                        assert!(params["approvalPolicy"].is_null());
                        assert!(params["sandboxPolicy"].is_null());
                        assert!(params["permissions"].is_null());
                        assert_eq!(params["collaborationMode"], json!(expected_submitted_mode));
                        Some(json!({"result": {"turn": {"id": "fresh", "items": [], "status": "inProgress"}}}))
                    }
                    method => panic!("unexpected reconnect request: {method}"),
                })).await?);
            }
            Ok::<_, color_eyre::Report>(methods)
        });
        let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
        std::fs::write(
            app.config
                .codex_home
                .join("tui-thread-reference-capabilities"),
            "not a directory",
        )?;
        session.remember_task_tool_thread(id);
        let transport = crate::dynamic_tools_mcp::ThreadToolTransport::Mcp(Arc::new(
            crate::dynamic_tools_mcp::DynamicToolMcpServer::start(
                session.request_handle(),
                codex_app_server_protocol::ThreadStartParams::default(),
                app.config.features.get().clone(),
                app.app_event_tx.clone(),
                app.dynamic_tool_status_updates.clone(),
                /*worktrees*/ None,
                /*sidebar_backend*/ None,
            )
            .await?,
        ));
        let mut overrides = None;
        transport.configure_mcp(&mut overrides, Some(id));
        let mcp = overrides.unwrap().remove("mcp_servers.codex_tui").unwrap();
        let client = codex_http_client::HttpClientBuilder::new().build_direct()?;
        let call_mcp = || {
            client
                .post(mcp["url"].as_str().unwrap())
                .header(
                    "Authorization",
                    mcp["http_headers"]["Authorization"].as_str().unwrap(),
                )
                .header("Accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", "2026-07-28")
                .header("MCP-Method", "tools/call")
                .header("MCP-Name", "list_threads")
                .json(
                    &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                        "name": "list_threads", "arguments": {}, "_meta": {"threadId": id,
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}}
                    }}),
                )
        };

        app.chat_widget.remote_connection =
            crate::status::remote_connection::remote_connection_status_value(
                &app.app_server_target,
                Some("1.0.0"),
            );
        let mut tui = crate::tui::test_support::make_test_tui()?;
        if pending_profile {
            app.runtime_approvals_reviewer_override = Some(ApprovalsReviewer::User);
            app.threads.overview.requested_permission_profiles.insert(
                id,
                PermissionProfileSelection {
                    profile_id: "server-only".into(),
                    approval_policy: None,
                    approvals_reviewer: None,
                    display_label: "server-only".into(),
                },
            );
        }
        if edit_offline {
            let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
            app.chat_widget.show_bottom_pane_view(Box::new(view));
        }
        app.bind_test_backend(session.backend_id());
        let foreign_owner = crate::backend_id::BackendId::new();
        let foreign_thread = ThreadId::new();
        app.backend_registry.observe(foreign_owner, foreign_thread);
        app.backend_registry.observe(session.backend_id(), id);
        let foreign_approval = exec_approval_request(
            foreign_thread,
            "turn-a",
            "item-a",
            /*approval_id*/ None,
        );
        let local_approval =
            exec_approval_request(id, "turn-b", "item-b", /*approval_id*/ None);
        app.threads
            .pending_app_server_requests
            .note_server_request(&foreign_approval);
        app.threads
            .pending_app_server_requests
            .note_server_request(&local_approval);
        app.threads
            .overview
            .dispatched_requests
            .entry(foreign_thread)
            .or_default();
        app.threads
            .thread_event_channels
            .insert(foreign_thread, ThreadEventChannel::new(/*capacity*/ 4));
        app.backend_event_generations
            .insert(foreign_owner, uuid::Uuid::new_v4());
        let source_sender = app.backend_completion_sender(foreign_owner);
        let stale_sender = app.backend_completion_sender(session.backend_id());
        app.begin_reconnect();
        if deferred_notice {
            assert_eq!(
                app.agents_overview
                    .view_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .server_version_notice,
                None
            );
        }
        if edit_offline {
            for key in [KeyCode::Esc, KeyCode::Enter] {
                app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key.into()))
                    .await?;
            }
            assert!(!app.chat_widget.has_active_view());
            assert_eq!(app.chat_widget.composer_text_with_pending(), "kept draft");
            app.handle_tui_event(
                &mut tui,
                &mut session,
                TuiEvent::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)),
            )
            .await?;
            assert!(!app.chat_widget.has_queued_follow_up_messages());
            assert!(
                !app.chat_widget
                    .capture_thread_input_state()
                    .unwrap()
                    .recovered_queue
            );
        }
        let stale_picker_refresh = app.agents_mut().begin_picker_refresh(id).unwrap();
        app.agents_mut().backfilled = true;
        app.rate_limit_refresh_state
            .start(
                RateLimitRefreshOrigin::Recovery,
                &mut app.rate_limit_hard_stop_generation,
            )
            .unwrap();
        let before_disconnect = Instant::now();
        app.recap.note_focus_lost(before_disconnect);
        for _ in 0..3 {
            app.recap
                .note_turn_finished(&TurnStatus::Completed, before_disconnect);
        }
        app.schedule_recap_check(id, Instant::now());
        app.pending_managed_worktree_creation = true;
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .creating_worktree = true;
        let old_sender = app.app_event_tx.clone();
        let backend_id = session.backend_id();
        session.thread_settings_update_supported = !legacy_preset;
        session = session.with_thread_tool_transport(transport);
        let connected = app.prepare_reconnect(&session).await?;
        let paused = call_mcp().send().await?.text().await?;
        assert!(
            paused.contains("TUI is reconnecting; tool was not sent"),
            "{paused}"
        );
        // Leave the completion on the old receiver. The same backend ID survives reconnect.
        let preview = app
            .open_document_tab(
                &session,
                id,
                codex_app_server_client::AppServerPath::from_app_server("plan.md"),
                codex_utils_path_uri::PathUri::parse("file:///workspace/plan.md")?.into(),
                crate::markdown_render::PreviewTarget::Unknown,
                crate::app::sidebar_document::DocumentOrigin::Model,
            )
            .expect("pending model preview");
        app.model_preview_load = Some(preview);
        app.finish_reconnect(&mut tui, &mut session, &mut events, connected, "2.1.0")
            .await?;
        assert_eq!(session.backend_id(), backend_id);
        assert!(app.model_preview_load.is_none());
        assert!(!app.threads.sidebars[&Some(id)].documents[&preview].model_loading());
        assert!(
            app.threads
                .pending_app_server_requests
                .contains_server_request(&foreign_approval)
        );
        assert!(
            !app.threads
                .pending_app_server_requests
                .contains_server_request(&local_approval)
        );
        assert!(
            app.threads
                .overview
                .dispatched_requests
                .contains_key(&foreign_thread)
        );
        assert!(
            app.threads
                .thread_event_channels
                .contains_key(&foreign_thread)
        );
        source_sender.send(AppEvent::TaskToolsAvailable {
            backend_id: foreign_owner,
            thread_id: foreign_thread,
        });
        stale_sender.send(AppEvent::TaskToolsAvailable {
            backend_id,
            thread_id: id,
        });
        let (_tx, mut empty_events) = tokio::sync::mpsc::unbounded_channel();
        let queued: Vec<_> = std::iter::from_fn(|| {
            app.saved_openings
                .next_event(&mut empty_events)
                .now_or_never()
                .flatten()
        })
        .collect();
        let completions: Vec<_> = queued
            .into_iter()
            .filter_map(|event| app.accept_backend_completion(event))
            .collect();
        assert!(
            matches!(completions.as_slice(), [AppEvent::TaskToolsAvailable { backend_id, thread_id }] if *backend_id == foreign_owner && *thread_id == foreign_thread)
        );
        if edit_offline {
            assert!(!app.chat_widget.has_active_view());
            assert!(
                app.agents_overview
                    .view_state
                    .lock()
                    .unwrap()
                    .connection_notice
                    .is_none()
            );
        }
        assert!(app.threads.pending_server_profiles.is_empty());
        assert!(
            app.threads
                .overview
                .requested_permission_profiles
                .is_empty()
        );
        for config in [&app.config, app.chat_widget.config_ref()] {
            assert_eq!(
                config.permissions.permission_profile(),
                &PermissionProfile::Disabled
            );
            assert_eq!(
                config.permissions.approval_policy.value(),
                AskForApproval::Never.to_core()
            );
            assert_eq!(config.approvals_reviewer, ApprovalsReviewer::User);
        }
        let primary = app.root_session().await.unwrap();
        assert_eq!(primary.permission_profile, PermissionProfile::Disabled);
        assert_eq!(primary.approval_policy, AskForApproval::Never);
        assert_eq!(app.runtime_permission_profile_override, None);
        assert_eq!(app.runtime_approvals_reviewer_override, None);
        assert!(!app.pending_managed_worktree_creation);
        assert!(
            !app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .creating_worktree
        );
        assert!(!app.reconnect.offline);
        assert!(!app.thread_unavailable(id));
        assert!(!app.agents().backfilled);
        assert!(
            app.rate_limit_refresh_state
                .start(
                    RateLimitRefreshOrigin::Recovery,
                    &mut app.rate_limit_hard_stop_generation
                )
                .is_some()
        );
        assert!(app.agents_mut().begin_picker_refresh(id).is_some());
        assert!(
            app.agents_mut()
                .finish_picker_refresh(id, stale_picker_refresh)
                .is_none()
        );
        // Let the rebound timer become due without depending on machine uptime.
        tokio::time::pause();
        tokio::time::advance(recap::RECAP_DELAY).await;
        tokio::time::resume();
        let mut deferred = Vec::new();
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            loop {
                let event = events.recv().await.expect("rebound recap event");
                if matches!(event, AppEvent::CheckRecap { thread_id } if thread_id == id) {
                    break;
                }
                deferred.push(event);
            }
        })
        .await?;
        for event in deferred {
            app.app_event_tx.send(event);
        }
        let ready = call_mcp().send().await?.text().await?;
        assert!(ready.contains("threads"), "{ready}");
        assert_eq!(
            app.chat_widget.remote_connection,
            crate::status::remote_connection::remote_connection_status_value(
                &app.app_server_target,
                Some("2.0.0")
            )
        );
        assert!(old_sender.channel().is_closed());
        assert!(session.task_tools_available(id));
        assert_eq!(app.current_displayed_thread_id(), Some(id));
        assert_eq!(
            app.chat_widget.effective_collaboration_mode(),
            expected_mode
        );
        assert!(app.model_catalog.collaboration_modes.is_empty());
        assert!(
            app.chat_widget
                .model_catalog()
                .collaboration_modes
                .is_empty()
        );
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            if edit_offline {
                "old queued input"
            } else {
                "kept draft"
            }
        );
        let history = drain_history(&mut app, &mut tui, &mut session, &mut events).await?;
        let notices = history
            .lines()
            .filter(|line| {
                line.contains("Couldn't confirm whether")
                    || line.contains("background Codex service")
            })
            .collect::<Vec<_>>()
            .join("\n");
        if deferred_notice {
            assert_snapshot!(notices, @r###"
⚠ A background Codex service is running v2.0.0, older than your Codex CLI
"###);
        } else if edit_offline {
            assert!(notices.contains("unacknowledged prompt"));
        } else {
            assert_eq!(notices, "");
        }
        assert_eq!(history.matches("only once").count(), 1);
        if edit_offline {
            assert!(app.chat_widget.has_queued_follow_up_messages());
            assert!(!app.chat_widget.maybe_send_next_queued_input());
            app.handle_tui_event(
                &mut tui,
                &mut session,
                TuiEvent::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)),
            )
            .await?;
            assert_eq!(
                app.chat_widget.composer_text_with_pending(),
                "unacknowledged prompt"
            );
            assert!(ops.try_recv().is_err());
        } else if legacy_preset {
            assert!(!app.chat_widget.maybe_send_next_queued_input());
            assert!(app.chat_widget.has_queued_follow_up_messages());
            assert_snapshot!(history.lines().find(|line| line.contains("Check /permissions")).unwrap(), @"■ The server did not confirm your permission change. Check /permissions before sending.");
        } else if recovered_queue {
            assert!(!app.chat_widget.has_queued_follow_up_messages());
            assert_snapshot!(
                "restored_conversation",
                render_bottom_popup(&app.chat_widget, /*width*/ 80)
            );
        } else {
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            app.chat_widget
                .restore_user_message_to_composer("fresh follow-up".into());
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            while let Ok(event) = events.try_recv() {
                app.handle_event(&mut tui, &mut session, event).await?;
            }
        }
        while let Ok(event) = events.try_recv() {
            app.handle_event(&mut tui, &mut session, event).await?;
        }
        session.shutdown().await?;
        let methods = server.await??;
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "thread/resume")
                .count(),
            2
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "turn/start")
                .count(),
            usize::from(!edit_offline && !legacy_preset)
        );
    }
    Ok(())
}

#[tokio::test]
async fn reconnect_reconciles_offscreen_pending_profile_before_restoring_permissions() -> Result<()>
{
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let primary = ThreadId::new();
    let displayed = ThreadId::new();
    let cwd = app.config.cwd.to_path_buf();
    app.config
        .permissions
        .set_permission_profile(PermissionProfile::Disabled)?;
    app.runtime_permission_profile_override =
        Some(RuntimePermissionProfileOverride::from_config(&app.config));
    let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.bind_test_backend(session.backend_id());
    app.bind_task_root(primary);
    app.bind_thread_view(Some(displayed));
    for id in [primary, displayed] {
        let mut session = test_thread_session(id, cwd.clone());
        session.permission_profile = PermissionProfile::Disabled;
        app.ensure_thread_channel(id)
            .store
            .lock()
            .await
            .set_session(session.clone(), Vec::new());
        if id == primary {
            app.upsert_agent_picker_thread(
                id, /*agent_nickname*/ None, /*agent_role*/ None,
                /*is_closed*/ false,
            );
        } else {
            app.chat_widget.handle_thread_session(session);
        }
    }
    app.threads.pending_server_profiles.insert(
        primary,
        PermissionProfileSelection {
            profile_id: "server-only".into(),
            approval_policy: None,
            approvals_reviewer: None,
            display_label: "server-only".into(),
        },
    );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
    };
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| {
            let id = request.params.as_ref().and_then(|params| params["threadId"].as_str());
            let thread = |id: ThreadId| json!({
                "id": id, "sessionId": id, "preview": "task", "ephemeral": false,
                "modelProvider": "test-provider", "createdAt": 1, "updatedAt": 2,
                "status": {"type": "idle"}, "cwd": cwd, "cliVersion": "0.0.0",
                "source": "cli", "turns": []
            });
            std::future::ready(Some(match request.method.as_str() {
                "thread/resume" => {
                    let pending = id == Some(primary.to_string().as_str());
                    json!({"result": {"thread": thread(if pending { primary } else { displayed }),
                        "model": "gpt-test", "modelProvider": "test-provider", "cwd": cwd,
                        "approvalPolicy": if pending { "on-request" } else { "never" },
                        "approvalsReviewer": "user",
                        "sandbox": {"type": if pending { "readOnly" } else { "dangerFullAccess" }},
                        "activePermissionProfile": if pending { Some(json!({"id": "server-only"})) } else { None },
                        "reasoningEffort": null}})
                }
                "thread/read" => json!({"result": {"thread": thread(ThreadId::from_string(id.unwrap()).unwrap())}}),
                "turn/start" => {
                    let params = request.params.as_ref().unwrap();
                    assert_eq!(params["permissions"], serde_json::Value::Null);
                    assert!(params["approvalPolicy"].is_null());
                    assert_eq!(params["sandboxPolicy"], json!(null));
                    json!({"result": {"turn": {"id": "fresh", "items": [], "status": "inProgress"}}})
                }
                "thread/list" | "thread/loaded/list" =>
                    json!({"result": {"data": [], "nextCursor": null}}),
                "thread/goal/get" => json!({"result": {"goal": null}}),
                method => panic!("unexpected reconnect request: {method}"),
            }))
        })
        .await
    });
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.begin_reconnect();
    // The displayed thread is editing /config when the connection returns.
    for ch in "/co".chars() {
        app.handle_tui_event(
            &mut tui,
            &mut session,
            TuiEvent::Key(KeyCode::Char(ch).into()),
        )
        .await?;
    }
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("› /config"));
    let connected = app.prepare_reconnect(&session).await?;
    app.finish_reconnect(
        &mut tui,
        &mut session,
        &mut events,
        connected,
        CODEX_CLI_VERSION,
    )
    .await?;
    assert!(app.threads.pending_server_profiles.contains_key(&primary));
    // Replay replaces the widget. Tab must still complete /config even though
    // /compact now sorts first.
    let menu = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    let choices = menu
        .lines()
        .filter(|line| line.contains("/compact") || line.contains("/config"))
        .map(str::trim_end)
        .collect::<Vec<_>>();
    assert_snapshot!(choices.join("\n"), @r"
      /compact  summarize conversation to prevent hitting the context limit
    › /config   configure Codex preferences
    ");
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Tab.into()))
        .await?;
    assert_eq!(app.chat_widget.composer_text_with_pending(), "/config ");

    app.select_agent_thread(&mut tui, &mut session, primary)
        .await?;
    assert!(!app.thread_unavailable(primary));
    assert!(!app.threads.pending_server_profiles.contains_key(&primary));
    assert_eq!(
        app.chat_widget
            .config_ref()
            .permissions
            .permission_profile(),
        &PermissionProfile::read_only()
    );
    assert_eq!(
        app.chat_widget
            .config_ref()
            .permissions
            .active_permission_profile()
            .as_ref()
            .map(|profile| profile.id.as_str()),
        Some("server-only")
    );
    app.chat_widget
        .restore_user_message_to_composer("safe follow-up".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    while let Ok(event) = events.try_recv() {
        if matches!(event, AppEvent::CodexOp(AppCommand::UserTurn { .. })) {
            app.handle_event(&mut tui, &mut session, event).await?;
        }
    }
    session.shutdown().await?;
    let methods = server.await??;
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "turn/start")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn reconnect_undoes_daybreak_only_if_the_model_switch_did_not_commit() -> Result<()> {
    for model in ["standard-only", "daybreak-compatible"] {
        let (mut app, _events, _) = make_test_app_with_channels().await;
        app.config.model = Some("standard-only".into());
        let session = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let id = ThreadId::new();
        app.bind_thread_view(Some(id));
        app.configure_test_thread(id);
        app.reconnect.interrupted_daybreak_switch =
            Some((session.backend_id().thread(id), "standard-only".into()));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        app.app_server_target = AppServerTarget::Remote {
            endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
        };
        let cwd = app.config.cwd.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut thread = json!({
                "id": id, "sessionId": id, "preview": "", "ephemeral": false,
                "daybreakEnabled": true, "modelProvider": "test", "createdAt": 1, "updatedAt": 2,
                "status": {"type": "idle"}, "cwd": cwd, "cliVersion": "0.0.0", "source": "cli", "turns": []
            });
            serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| {
                std::future::ready(Some(match request.method.as_str() {
                    "thread/resume" => json!({"result": {
                        "thread": thread, "model": model, "modelProvider": "test", "cwd": cwd,
                        "approvalPolicy": "never", "approvalsReviewer": "user",
                        "sandbox": {"type": "readOnly"}, "reasoningEffort": null
                    }}),
                    "thread/read" => json!({"result": {"thread": thread}}),
                    "thread/metadata/update" => {
                        let params = request.params.unwrap();
                        assert_eq!(params["threadId"], id.to_string());
                        assert_eq!(params["daybreakEnabled"], false);
                        thread["daybreakEnabled"] = json!(false);
                        json!({"result": {"thread": thread}})
                    }
                    method => panic!("unexpected reconnect request: {method}"),
                }))
            })
            .await
        });
        assert!(app.begin_reconnect());
        let connected = app.prepare_reconnect(&session).await?;
        connected.session.shutdown().await?;
        let methods = server.await??;
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "thread/metadata/update")
                .count(),
            usize::from(model == "standard-only")
        );
    }
    Ok(())
}

#[tokio::test]
async fn reconnect_exhaustion_and_unknown_initial_thread_stay_offline() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
    };
    drop(listener);
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let reconnect_thread = |id| {
        reconnect(
            crate::backend_id::BackendId::new(),
            app.app_server_target.clone(),
            app.config.clone(),
            app.local_settings.clone(),
            app.chat_widget.statusline_feature_enabled,
            id,
            /*interrupted_daybreak_switch*/ None,
            /*remote_cwd*/ None,
            crate::dynamic_tools_mcp::ThreadToolTransport::Dynamic,
            ReconnectPresentation::Conversation,
            Default::default(),
        )
    };
    assert!(reconnect_thread(None).await.is_err());
    let error = reconnect_thread(Some(ThreadId::new()))
        .await
        .err()
        .expect("reconnect should time out");
    assert_eq!(start.elapsed().as_secs(), 120);
    app.begin_reconnect();
    app.reconnect.failed = true;
    assert!(!app.can_retry_reconnect());
    app.bind_thread_view(Some(ThreadId::new()));
    let target = std::mem::replace(&mut app.app_server_target, AppServerTarget::Cloud);
    assert!(!app.can_retry_reconnect());
    app.app_server_target = target;
    app.reconnect_failed();
    assert_snapshot!(
        "reconnect_failed",
        format!(
            "{error}\n{}",
            super::disconnect::normalize_reconnect_status(&render_bottom_popup(
                &app.chat_widget,
                /*width*/ 80
            ))
        )
    );
    tokio::time::resume();
    let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    assert!(!app.chat_widget.has_active_view());
    app.chat_widget.toggle_vim_mode_and_notify();
    for key in [
        KeyCode::Esc.into(),
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        KeyCode::Char('d').into(),
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
    ] {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
            .await?;
    }
    assert!(app.reconnect.failed, "Vim Normal mode owns redo");
    app.chat_widget.toggle_vim_mode_and_notify();
    app.handle_tui_event(
        &mut tui,
        &mut session,
        TuiEvent::Key(KeyCode::Char('x').into()),
    )
    .await?;
    for keys in [
        vec![KeyCode::Enter.into()],
        vec![KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)],
        vec![
            KeyCode::Esc.into(),
            KeyEvent::new(KeyCode::Char('\u{0012}'), KeyModifiers::NONE),
        ],
    ] {
        app.reconnect_failed();
        for &key in &keys {
            app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
                .await?;
        }
        drain_app_events(&mut app, &mut tui, &mut session, &mut events).await?;
        assert!(app.is_offline());
        assert!(!app.reconnect.failed, "{keys:?} should start a retry");
        assert!(!app.chat_widget.has_active_view());
        assert_eq!(app.chat_widget.composer_text_with_pending(), "x");
    }
    // The configured list action takes precedence over the retry shortcut in both menus.
    let config = toml::from_str("[list]\naccept = 'ctrl-r'")?;
    let keymap = RuntimeKeymap::from_config(&config).map_err(|err| color_eyre::eyre::eyre!(err))?;
    app.chat_widget.apply_keymap_update(config, &keymap);
    app.keymap = keymap;
    app.reconnect_failed();
    let select_second = [
        KeyCode::Down.into(),
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
    ];
    for key in select_second {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
            .await?;
    }
    assert_matches!(
        app.handle_event(&mut tui, &mut session, events.try_recv()?)
            .await?,
        AppRunControl::Continue
    );
    for key in select_second {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
            .await?;
    }
    assert_matches!(
        app.handle_event(&mut tui, &mut session, events.try_recv()?)
            .await?,
        AppRunControl::Exit(ExitReason::UserRequested)
    );
    Ok(())
}

#[tokio::test]
async fn reconnect_timeout_during_typing_requires_confirming_draft_loss() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    app.bind_thread_view(Some(ThreadId::new()));
    app.begin_reconnect();
    app.chat_widget.insert_str("use option ");
    drain_app_events(&mut app, &mut tui, &mut session, &mut events).await?;

    app.reconnect_failed();
    for key in [KeyCode::Char('2'), KeyCode::Enter] {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key.into()))
            .await?;
    }
    assert_matches!(
        app.handle_event(&mut tui, &mut session, events.try_recv()?)
            .await?,
        AppRunControl::Continue
    );
    assert_snapshot!(
        "reconnect_discard_confirmation",
        render_bottom_popup(&app.chat_widget, /*width*/ 80)
    );

    // Holding Enter while moving to Discard must not confirm it.
    let repeat = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
    for key in [KeyCode::Down.into(), repeat, KeyCode::Up.into()] {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
            .await?;
    }
    assert!(events.try_recv().is_err());

    // Accepting the default returns to the editable draft.
    for key in [KeyCode::Enter, KeyCode::Char('2')] {
        app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key.into()))
            .await?;
    }
    assert!(!app.chat_widget.has_active_view());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "use option 2");
    assert!(events.try_recv().is_err());

    // Ctrl+C can arrive before the queued confirmation is dispatched.
    app.reconnect_failed();
    let cancel = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    for key in [KeyCode::Down.into(), KeyCode::Enter.into(), cancel] {
        assert_matches!(
            app.handle_tui_event(&mut tui, &mut session, TuiEvent::Key(key))
                .await?,
            AppRunControl::Continue
        );
    }
    drain_app_events(&mut app, &mut tui, &mut session, &mut events).await?;
    assert!(!app.chat_widget.has_active_view());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "use option 2");
    Ok(())
}

#[tokio::test]
async fn reconnect_allows_slow_hydration_but_bounds_a_stalled_server() -> Result<()> {
    for (delay, archived) in [(15, false), (15, true), (150, false)] {
        let (mut app, mut events, _) = make_test_app_with_channels().await;
        app.config.model = Some("gpt-test".into());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = crate::RemoteAppServerEndpoint::WebSocket {
            websocket_url: format!("ws://{}", listener.local_addr()?),
            auth_token: None,
        };
        let id = ThreadId::new();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            serve_reconnect_requests(
                tokio_tungstenite::accept_async(stream).await?,
                move |request| async move {
                    if request.method == "thread/resume" {
                        tokio::time::pause();
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        tokio::time::resume();
                        if archived {
                            return Some(json!({"error": {
                                "code": -32600,
                                "message": format!("session {id} is archived. Run `codex unarchive {id}` to unarchive it first."),
                            }}));
                        }
                    } else {
                        assert_eq!(request.method, "thread/read");
                    }
                    Some(json!({"error": {"code": -32600, "message": "thread no longer exists"}}))
                },
            )
            .await
        });
        let mut session = crate::start_embedded_app_server_for_picker(&app.config).await?;
        app.bind_test_backend(session.backend_id());
        let start = tokio::time::Instant::now();
        let result = reconnect(
            session.backend_id(),
            AppServerTarget::Remote {
                endpoint: endpoint.clone(),
            },
            app.config.clone(),
            app.local_settings.clone(),
            app.chat_widget.statusline_feature_enabled,
            Some(id),
            /*interrupted_daybreak_switch*/ None,
            /*remote_cwd*/ None,
            crate::dynamic_tools_mcp::ThreadToolTransport::Dynamic,
            ReconnectPresentation::Conversation,
            Default::default(),
        )
        .await;
        let elapsed = start.elapsed().as_secs();
        if delay == 15 {
            app.app_server_target = AppServerTarget::Remote { endpoint };
            app.bind_thread_view(Some(id));
            app.bind_task_root(id);
            let cached = test_thread_session(id, app.config.cwd.to_path_buf());
            app.ensure_thread_channel(id)
                .store
                .lock()
                .await
                .set_session(cached, Vec::new());
            app.chat_widget
                .restore_user_message_to_composer("unavailable draft".into());
            app.begin_reconnect();
            let mut tui = crate::tui::test_support::make_test_tui()?;
            app.finish_reconnect(
                &mut tui,
                &mut session,
                &mut events,
                result?,
                CODEX_CLI_VERSION,
            )
            .await?;
            assert!(app.thread_unavailable(id));
            app.handle_tui_event(
                &mut tui,
                &mut session,
                TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            )
            .await?;
            assert_eq!(
                app.chat_widget.composer_text_with_pending(),
                "unavailable draft"
            );
            assert_eq!(app.chat_widget.is_archived_view(), archived);
            if archived {
                let notice = render_bottom_popup(&app.chat_widget, /*width*/ 80);
                assert!(notice.contains("This thread was archived"));
                assert!(notice.contains("Press U to unarchive"));
            } else {
                let history = drain_history(&mut app, &mut tui, &mut session, &mut events).await?;
                let history =
                    &history[history.find("• This conversation is unavailable").unwrap()..];
                assert_snapshot!(
                    "unavailable_conversation",
                    format!(
                        "{history}\n{}",
                        render_bottom_popup(&app.chat_widget, /*width*/ 80)
                    )
                    .replace(
                        &test_path_buf("/tmp/project").display().to_string(),
                        "/tmp/project"
                    )
                );
            }
            session.shutdown().await?;
            assert!((15..120).contains(&elapsed), "{elapsed}");
            let methods = server.await??;
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| *method == "initialize")
                    .count(),
                1
            );
        } else {
            tokio::time::resume();
            assert_eq!(
                result.err().expect("resume should time out").to_string(),
                "Automatic reconnect timed out while resuming the conversation."
            );
            assert_eq!(elapsed, 120);
            server.abort();
        }
    }
    Ok(())
}

pub(super) async fn drain_history(
    app: &mut App,
    tui: &mut tui::Tui,
    session: &mut AppServerSession,
    events: &mut mpsc::UnboundedReceiver<AppEvent>,
) -> Result<String> {
    while let Ok(event) = events.try_recv() {
        if matches!(
            event,
            AppEvent::InsertHistoryCell(_)
                | AppEvent::CodexOp(AppCommand::UserTurn { .. })
                | AppEvent::BeginThreadSwitchHistoryReplayBuffer
                | AppEvent::EndInitialHistoryReplayBuffer
        ) {
            crate::boxed_future!(app.handle_event(tui, session, event)).await?;
        }
    }
    Ok(lines_to_single_string(
        &app.transcript_cells
            .iter()
            .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
            .collect::<Vec<_>>(),
    ))
}

#[tokio::test]
async fn interrupt_failure_reaches_its_original_store_while_another_backend_is_offline()
-> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let owner = server.backend_id();
    app.backend_event_generations.insert(owner, Uuid::new_v4());
    // The server rejects this interrupt because it has no matching thread.
    let id = ThreadId::new();
    app.try_submit_active_thread_op_via_app_server(&mut server, id, &AppCommand::Interrupt)
        .await?;
    let source = app.threads.thread_event_channels.remove(&id).unwrap().store;

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    app.bind_test_backend(crate::backend_id::BackendId::new());
    app.reconnect.offline = true;
    app.ensure_thread_channel(id);
    app.bind_thread_view(Some(id));
    let completion = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        app.saved_openings.next_event(&mut events),
    )
    .await?
    .unwrap();
    assert_matches!(
        source.lock().await.buffer.front(),
        Some(ThreadBufferedEvent::InterruptFailure(_))
    );
    let Some(event @ AppEvent::ThreadInterruptFailed(_)) =
        app.accept_backend_completion(completion)
    else {
        panic!("expected an interrupt failure on the surviving backend");
    };
    app.handle_event(&mut tui, &mut server, event).await?;
    assert_eq!(source.lock().await.buffer.len(), 1);
    assert!(!app.has_queued_thread_events());
    let replacement = &app.threads.thread_event_channels[&id].store;
    assert!(replacement.lock().await.buffer.is_empty());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn interrupt_failure_displays_once_when_replay_beats_live_delivery() -> Result<()> {
    enum Delivery {
        Disconnect,
        Live,
        Replay,
    }
    for delivery in [Delivery::Disconnect, Delivery::Live, Delivery::Replay] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let owner = server.backend_id();
        app.backend_event_generations.insert(owner, Uuid::new_v4());
        let id = ThreadId::new();
        app.bind_thread_view(Some(id));
        app.try_submit_active_thread_op_via_app_server(&mut server, id, &AppCommand::Interrupt)
            .await?;
        let completion = tokio::time::timeout(
            Duration::from_secs(/*secs*/ 5),
            app.saved_openings.next_event(&mut events),
        )
        .await?
        .unwrap();
        // Runtime warnings are distinct rows. Startup warnings coalesce identical messages.
        app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
            turn_started_notification(id, "turn"),
        )));
        let source = Arc::clone(&app.threads.thread_event_channels[&id].store);
        source.lock().await.rebase_buffer_after_session_refresh();
        let snapshot = source.lock().await.snapshot();
        assert_eq!(snapshot.events.len(), 1);
        if matches!(delivery, Delivery::Disconnect) {
            app.cancel_dynamic_tools_for_backend(owner);
            assert!(app.accept_backend_completion(completion).is_none());
        } else {
            let event = app.accept_backend_completion(completion).unwrap();
            app.handle_event(&mut tui, &mut server, event).await?;
            assert!(app.has_queued_thread_events());
        }
        if !matches!(delivery, Delivery::Live) {
            app.replay_thread_snapshot(snapshot, /*resume_restored_queue*/ false);
        }
        app.drain_active_thread_events(&mut tui).await?;
        let history = drain_history(&mut app, &mut tui, &mut server, &mut events).await?;
        assert_eq!(
            history.matches("Failed to interrupt turn:").count(),
            1,
            "{history}"
        );
        source.lock().await.rebase_buffer_after_session_refresh();
        assert!(source.lock().await.buffer.is_empty());
        server.shutdown().await?;
    }
    Ok(())
}
