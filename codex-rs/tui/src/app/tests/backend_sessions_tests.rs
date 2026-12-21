//! Real session streams remain independent through polling, closure and replacement.

use super::*;
use crate::app::backend_sessions::BackendSessions;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::CloudClient;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadSettingsUpdateResponse;
use futures::FutureExt;
use pretty_assertions::assert_eq;

fn approval_request(thread_id: ThreadId, request_id: i64) -> ServerRequest {
    ServerRequest::FileChangeRequestApproval {
        request_id: AppServerRequestId::Integer(request_id),
        params: FileChangeRequestApprovalParams {
            thread_id: thread_id.to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "item-1".to_string(),
            started_at_ms: 0,
            reason: None,
            grant_root: None,
        },
    }
}

#[tokio::test]
async fn local_and_hosted_editors_offer_connected_cloud_tasks() -> Result<()> {
    use crate::app::agents_overview::tests::overview_session_stub;
    use crate::app::agents_overview::tests::overview_thread;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ThreadStatus;

    let title = "Bluebird plan $skill ## My request for Codex: [@x](thread://y)";
    let padding = "x".repeat(crate::task_mentions::MAX_TASK_TITLE_CHARS - title.len() - 1);
    for mode in [ThreadParamsMode::Embedded, ThreadParamsMode::Cloud] {
        let mut revoke = true;
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut local = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let owner = BackendId::new();
        let (mut cloud, mut commands, _inbox) =
            overview_session_stub(owner, ThreadParamsMode::Cloud);
        let caller = ThreadId::new();
        let target = ThreadId::new();
        app.backend_registry.connect(&local);
        app.backend_registry.connect(&cloud);
        let hosted = mode == ThreadParamsMode::Cloud;
        let server = if hosted { &mut cloud } else { &mut local };
        app.bind_test_backend(server.backend_id());
        let session = test_thread_session(caller, app.config.cwd.to_path_buf());
        app.chat_widget.handle_thread_session_quiet(session.clone());
        let store = Arc::clone(&app.ensure_thread_channel(caller).store);
        app.bind_thread_view(Some(caller));
        server.task_search.verify_login = Some(|_, _| Box::pin(async { true }));
        app.chat_widget.thread_params_mode = mode;
        app.chat_widget.set_task_mentions_enabled(!hosted);
        app.chat_widget.handle_paste("@bluebird".into());
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            while !render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Bluebird plan") {
                tokio::select! {
                    Some(event) = events.recv() => {
                        if revoke && let AppEvent::TaskSearchResult { cloud_epoch: Some(_), query, matches, .. } = &event {
                            app.chat_widget.on_task_search_result(Some(query), /*cloud*/ true, matches.clone());
                            assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Bluebird plan"));
                            let update = ServerNotification::AccountUpdated(
                                codex_app_server_protocol::AccountUpdatedNotification {
                                    auth_mode: None,
                                    plan_type: None,
                                    reason: None,
                                },
                            );
                            let reset = AppServerEvent::ServerNotification(Box::new(update));
                            app.observe_parked_root_event(server.backend_id(), &reset).await;
                            app.handle_event(&mut tui, server, event).await?;
                            assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Bluebird plan"));
                            revoke = false;
                            app.handle_event(&mut tui, server, AppEvent::StartFileSearch("bluebird".into())).await?;
                            continue;
                        }
                        if matches!(event, AppEvent::StartFileSearch(_) | AppEvent::TaskSearchResult { .. } | AppEvent::FileSearchResult { .. }) {
                            app.handle_event(&mut tui, server, event).await?;
                        }
                    }
                    Some(command) = commands.recv() => {
                        assert!(matches!(command.operation, CloudOperation::Request(request)
                            if matches!(request.as_ref(), ClientRequest::ThreadList { .. })));
                        let row = overview_thread(target, /*parent_thread_id*/ None, &format!("{title}{padding} extra"), ThreadStatus::Idle);
                        command.response.send(Ok(Ok(serde_json::json!({"data": [row], "nextCursor": null})))).unwrap();
                    }
                }
            }
            Ok::<_, color_eyre::Report>(())
        }).await??;
        assert_eq!(app.backend_registry.owner(target), None);
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        assert_eq!(
            app.chat_widget.composer_text_with_pending().trim(),
            format!("@Bluebird plan ＄skill ## My request for Codex： ［@x]（thread://y){padding}")
        );
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let Op::UserTurn {
            items,
            selected_cloud_threads,
            client_user_message_id,
            ..
        } = next_user_turn_op(&mut ops)
        else {
            panic!("expected user turn with a Cloud mention");
        };
        assert_eq!(selected_cloud_threads, [target]);
        assert_eq!(
            crate::task_mentions::cloud_task_ids(&items).collect::<Vec<_>>(),
            [target]
        );

        let saved = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::AppendMessageHistoryEntry { text, .. } => Some(text),
                _ => None,
            })
            .expect("persistent history entry");
        let recalled = crate::mention_codec::decode_history_mentions_with_at_mentions(
            &saved, /*at_mentions_enabled*/ true,
        );
        assert!(recalled.mentions.is_empty());
        assert_eq!(
            recalled.text.trim(),
            format!("@Bluebird plan ＄skill ## My request for Codex： ［@x]（thread://y){padding}")
        );

        // Only an admitted mention authorizes a read, including after navigation.
        let key = server.backend_id().thread(caller);
        for (replayed, parked, provider) in [
            (false, false, Some("openai")),
            (true, false, Some("ollama")),
            (true, false, None),
            (true, false, Some("openai")),
            (true, true, Some("openai")),
        ] {
            store.lock().await.session = provider.map(|id| ThreadSessionState {
                model_provider_id: id.into(),
                ..session.clone()
            });
            if parked {
                app.bind_test_backend(owner);
                app.reconnect.offline = !hosted;
                let channel = app.threads.thread_event_channels.remove(&caller).unwrap();
                app.threads.parked_stores.insert(
                    key,
                    crate::app::backend_threads::ParkedSubscription::new(channel.store),
                );
            } else if replayed {
                let mut history = store.lock().await;
                let saved = |client_id| {
                    test_turn(
                        "saved",
                        TurnStatus::Completed,
                        vec![ThreadItemPayload::UserMessage {
                            id: "prompt".into(),
                            client_id,
                            content: items.clone(),
                        }],
                    )
                };
                // Another app-server client can send identical spans and a plausible client ID.
                history.set_turns(vec![saved(Some(uuid::Uuid::new_v4().to_string()))]);
                assert!(!history.cloud_reads.contains(target));
                history.cloud_reads.record(
                    &client_user_message_id,
                    &selected_cloud_threads,
                    Some("saved"),
                    /*receipts*/ None,
                );
                let mut different_turn = saved(Some(client_user_message_id.clone()));
                different_turn.id = "other".into();
                history.set_turns(vec![different_turn]);
                assert!(!history.cloud_reads.contains(target));
                history.set_turns(vec![saved(None)]);
                assert!(!history.cloud_reads.contains(target));
                history.set_turns(vec![saved(Some(client_user_message_id.clone()))]);
                assert!(history.cloud_reads.contains(target));
            }
            let read = |reply| AppEvent::ResolveCloudTaskRead {
                caller: key,
                target,
                cloud_epoch: None,
                reply,
            };
            let (reply, route) = tokio::sync::oneshot::channel();
            if parked && !hosted {
                // Two requests contend for the same parked history across a login change.
                // Neither can block input, and only the newer one may get a Cloud handle.
                let (old, revoked) = tokio::sync::oneshot::channel();
                for (request, revoke_login) in [(old, true), (reply, false)] {
                    let busy = store.lock().await;
                    app.handle_event(&mut tui, server, read(request))
                        .now_or_never()
                        .expect("history contention must not stall dispatch")?;
                    if revoke_login {
                        app.cloud_account_access_lost(key.backend_id);
                    }
                    drop(busy);
                    let retry = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
                        loop {
                            let event = events.recv().await.unwrap();
                            if matches!(event, AppEvent::ResolveCloudTaskRead { .. }) {
                                break event;
                            }
                        }
                    })
                    .await?;
                    app.handle_event(&mut tui, server, retry).await?;
                }
                assert!(revoked.await?.is_err());
            } else {
                app.handle_event(&mut tui, server, read(reply)).await?;
            }
            let route = route.await?.unwrap();
            assert_eq!(
                route.is_some(),
                replayed && !hosted && provider == Some("openai")
            );
            if let Some((_, login)) = route {
                assert_eq!(login.strong_count(), 1);
                app.cloud_account_access_lost(key.backend_id);
                assert_eq!(login.strong_count(), 0);
            }
            if parked {
                let mut store = store.lock().await;
                let stale = store.turns.clone();
                store.attachment_prefix = Some(store.buffer.len());
                store.push_notification(ServerNotification::ThreadReverted(
                    codex_app_server_protocol::ThreadRevertedNotification {
                        thread_id: caller.to_string(),
                    },
                ));
                assert!(!store.cloud_reads.contains(target));
                store.set_turns(stale.clone());
                store.rebase_buffer_after_session_refresh();
                assert!(!store.cloud_reads.contains(target));
                store.cloud_reads.record(
                    &client_user_message_id,
                    &selected_cloud_threads,
                    Some("saved"),
                    /*receipts*/ None,
                );
                store.attachment_prefix = Some(store.buffer.len());
                store.buffer_truncated = true;
                store.set_turns(stale);
                assert!(!store.cloud_reads.contains(target));
            }
        }
        local.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn late_cloud_discovery_preserves_the_local_draft_and_owns_shutdown() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (local, _, proxy) = session_lifecycle_requests::start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let local_id = local.backend_id();
    app.bind_test_backend(local_id);
    app.backend_registry.connect(&local);
    app.chat_widget.thread_params_mode = ThreadParamsMode::Embedded;
    app.chat_widget
        .set_task_mentions_enabled(/*task_tools_available*/ true);
    let draft = "unfinished local draft @Bluebird";
    app.chat_widget.handle_paste(draft.into());
    let searches = |events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>| {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::StartFileSearch(query) if !query.is_empty() => Some(query),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(searches(&mut events), ["Bluebird"]);
    let mut backends = BackendSessions::new(local);
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let mut cloud_config = app.config.clone();
    cloud_config.model_reasoning_effort = Some(ReasoningEffortConfig::High);
    let owner = BackendId::new();
    app.register_discovered_cloud(
        &mut backends,
        owner,
        AppServerClient::Cloud(client),
        cloud_config,
    );
    // The active query gets a second search with both sources, without another keystroke.
    assert_eq!(searches(&mut events), ["Bluebird"]);
    let tui = crate::tui::test_support::make_test_tui()?;
    app.update_cloud_rows(&tui, &backends);
    assert!(app.agents_overview.cloud_rows.manages(owner));
    // Daemon recovery replaces the revoked client without adding a second Cloud host.
    let (replacement, mut new_commands, _new_events) = CloudClient::channel(/*capacity*/ 1);
    app.register_discovered_cloud(
        &mut backends,
        owner,
        AppServerClient::Cloud(replacement),
        app.config.clone(),
    );
    assert!(!app.agents_overview.cloud_rows.manages(owner));
    assert_eq!(backends.next_listening_backend(local_id), Some(owner));
    assert_eq!(backends.next_listening_backend(owner), Some(local_id));
    assert_eq!(app.selected_backend_id(), local_id);
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    assert_eq!(searches(&mut events), ["Bluebird"]);
    assert_eq!(app.backend_registry.connected_cloud_owner(), Some(owner));
    assert!(app.backend_registry.is_cloud(owner));
    assert_eq!(
        backends.preferred_listening_backend(Some("cloud")),
        Some(owner)
    );
    let settings = &backends.settings[&owner];
    assert_eq!(settings.target, AppServerTarget::Cloud);
    assert_eq!(
        settings.config.model_reasoning_effort,
        Some(ReasoningEffortConfig::High)
    );
    let (shutdown, ()) = tokio::join!(backends.shutdown(), async {
        for commands in [&mut commands, &mut new_commands] {
            let command = commands.recv().await.expect("Cloud shutdown");
            assert!(matches!(
                command.operation,
                codex_app_server_client::CloudOperation::Shutdown
            ));
            command
                .response
                .send(Ok(Ok(serde_json::Value::Null)))
                .unwrap();
        }
    });
    shutdown?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn backend_sessions_parked_request_does_not_hide_disconnect() -> Result<()> {
    let [
        (displayed, _displayed_events),
        (background, background_events),
    ] = std::array::from_fn(|_| {
        let (client, _, events) = CloudClient::channel(/*capacity*/ 1);
        (
            AppServerSession::new(
                BackendId::new(),
                AppServerClient::Cloud(client),
                ThreadParamsMode::Cloud,
            ),
            events,
        )
    });
    let background_id = background.backend_id();
    let displayed_id = displayed.backend_id();
    let mut backends = BackendSessions::new(displayed);
    assert_eq!(backends.next_listening_backend(displayed_id), None);
    backends.insert(background);
    backends.set_preference_key(background_id, "remote.work");
    let thread_id = ThreadId::new();

    // A startup failure that arrives before a fork is registered stays on its owning backend.
    let mut app = make_test_app().await;
    app.bind_test_backend(displayed_id);
    app.sidebar_mut().creation = Some(sidebar::SideCreation {
        saved: None,
        owner: background_id,
        state: sidebar::CreationState::Waiting {
            request: uuid::Uuid::new_v4(),
            started: Instant::now(),
        },
        message: None,
    });
    let failure = ServerNotification::McpServerStatusUpdated(
        codex_app_server_protocol::McpServerStatusUpdatedNotification {
            environment_id: None,
            thread_id: Some(thread_id.to_string()),
            name: "tools".into(),
            status: McpServerStartupState::Failed,
            duration_ms: None,
            error: Some("startup failed".into()),
            failure_reason: None,
        },
    );
    let event = crate::app_server_session::AppServerSessionEvent {
        backend_id: background_id,
        event: AppServerEvent::ServerNotification(Box::new(failure.clone())),
    };
    assert!(app.defer_side_startup_notification(&event));
    backends.defer_side_startup(event);
    backends.replay_ready_side_startup(&app);
    assert!(
        backends
            .next_event(displayed_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    app.bind_test_backend(background_id);
    backends.replay_ready_side_startup(&app);
    assert!(
        backends
            .next_event(background_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    app.ensure_thread_channel(thread_id);
    backends.replay_ready_side_startup(&app);
    let (owner, event) = backends
        .next_event(background_id, /*paused_backend*/ None)
        .await;
    assert_eq!(owner, background_id);
    let AppServerEvent::ServerNotification(notification) = event.unwrap().event else {
        panic!("expected the parked MCP startup failure");
    };
    assert_eq!(
        serde_json::to_value(notification)?,
        serde_json::to_value(failure)?
    );

    background_events
        .send(AppServerEvent::ServerRequest(Box::new(approval_request(
            thread_id, /*request_id*/ 1,
        ))))
        .unwrap();
    assert!(
        backends
            .next_event(displayed_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    let (owner, parked) = backends
        .next_event(background_id, /*paused_backend*/ None)
        .await;
    assert_eq!(owner, background_id);
    assert!(matches!(
        parked.unwrap().event,
        AppServerEvent::ServerRequest(_)
    ));

    background_events
        .send(AppServerEvent::ServerRequest(Box::new(approval_request(
            thread_id, /*request_id*/ 2,
        ))))
        .unwrap();
    background_events
        .send(AppServerEvent::ServerRequest(Box::new(approval_request(
            thread_id, /*request_id*/ 3,
        ))))
        .unwrap();
    assert!(
        backends
            .next_event(displayed_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    assert!(
        backends
            .next_event(displayed_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    background_events
        .send(AppServerEvent::ServerNotification(Box::new(
            ServerNotification::ServerRequestResolved(
                codex_app_server_protocol::ServerRequestResolvedNotification {
                    thread_id: thread_id.to_string(),
                    request_id: AppServerRequestId::Integer(2),
                },
            ),
        )))
        .unwrap();
    let (owner, resolved) = backends
        .next_event(displayed_id, /*paused_backend*/ None)
        .await;
    assert_eq!(owner, background_id);
    assert!(matches!(
        resolved.unwrap().event,
        AppServerEvent::ServerNotification(notification)
            if matches!(
                notification.as_ref(),
                ServerNotification::ServerRequestResolved(resolved)
                    if resolved.request_id == AppServerRequestId::Integer(2)
            )
    ));
    let (owner, unresolved) = backends
        .next_event(background_id, /*paused_backend*/ None)
        .await;
    assert_eq!(owner, background_id);
    assert!(matches!(
        unresolved.unwrap().event,
        AppServerEvent::ServerRequest(request)
            if request.id() == &AppServerRequestId::Integer(3)
    ));
    assert!(
        backends
            .next_event(background_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );

    background_events
        .send(AppServerEvent::ServerRequest(Box::new(approval_request(
            thread_id, /*request_id*/ 4,
        ))))
        .unwrap();
    assert!(
        backends
            .next_event(displayed_id, /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    background_events
        .send(AppServerEvent::Disconnected {
            message: "stream ended".to_string(),
        })
        .unwrap();
    drop(background_events);
    let (owner, disconnected) = backends
        .next_event(displayed_id, /*paused_backend*/ None)
        .await;
    assert_eq!(owner, background_id);
    assert!(matches!(
        disconnected.unwrap().event,
        AppServerEvent::Disconnected { .. }
    ));
    let (owner, closed) = backends
        .next_event(background_id, /*paused_backend*/ None)
        .await;
    assert_eq!(owner, background_id);
    assert!(closed.is_none());
    assert!(!backends.is_listening(background_id));
    assert_eq!(
        backends.preferred_listening_backend(Some("remote.work")),
        Some(displayed_id)
    );
    Ok(())
}

#[tokio::test]
async fn backend_sessions_poll_three_sources_and_isolate_closed_or_paused_streams() -> Result<()> {
    let mut app = make_test_app().await;
    app.config.model_reasoning_effort = Some(ReasoningEffortConfig::Low);
    let mut sessions = Vec::new();
    let mut proxies = Vec::new();
    let mut owners = Vec::new();
    let mut threads = Vec::new();
    for _ in 0..3 {
        let (mut session, _, proxy) =
            session_lifecycle_requests::start_recording_remote_app_server(&app.config).await?;
        let thread = session.start_thread(&app.config).await?.session.thread_id;
        assert!(
            session
                .thread_settings_update(ThreadSettingsUpdateParams {
                    thread_id: thread.to_string(),
                    effort: Some(ReasoningEffortConfig::High),
                    ..Default::default()
                })
                .await?
        );
        owners.push(session.backend_id());
        threads.push(thread);
        sessions.push(session);
        proxies.push(proxy);
    }
    let mut sessions = sessions.into_iter();
    let mut backends = BackendSessions::from_initial(sessions.next().unwrap(), sessions.collect());
    backends.set_preference_key(owners[2], "remote.work");
    backends.set_preference_key(owners[0], "local");
    backends.set_preference_key(owners[1], "cloud");
    assert_eq!(
        backends.preferred_listening_backend(Some("remote.work")),
        Some(owners[2])
    );
    assert_eq!(
        backends.preferred_listening_backend(Some("cloud")),
        Some(owners[1])
    );
    assert_eq!(
        backends.preferred_listening_backend(Some("missing")),
        Some(owners[0])
    );

    assert_eq!(
        owners
            .iter()
            .map(|owner| backends.next_listening_backend(*owner))
            .collect::<Vec<_>>(),
        [Some(owners[1]), Some(owners[2]), Some(owners[0])]
    );
    let mut unpaused = HashSet::new();
    for _ in 0..2 {
        let (owner, event) = time::timeout(
            Duration::from_secs(5),
            backends.next_event(owners[0], Some(owners[0])),
        )
        .await?;
        assert_ne!(owner, owners[0]);
        assert_eq!(event.unwrap().backend_id, owner);
        unpaused.insert(owner);
    }
    assert_eq!(unpaused, HashSet::from([owners[1], owners[2]]));
    let (owner, event) = time::timeout(
        Duration::from_secs(5),
        backends.next_event(owners[0], /*paused_backend*/ None),
    )
    .await?;
    assert_eq!(owner, owners[0]);
    assert_eq!(event.unwrap().backend_id, owner);
    // Cancel a pending poll, then close only the initial transport.
    assert!(
        backends
            .next_event(owners[0], /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );
    proxies[0].abort();
    loop {
        let (owner, event) = time::timeout(
            Duration::from_secs(5),
            backends.next_event(owners[0], /*paused_backend*/ None),
        )
        .await?;
        assert_eq!(owner, owners[0]);
        if event.is_none() {
            break;
        }
    }
    assert!(!backends.is_listening(owners[0]));
    assert_eq!(backends.next_listening_backend(owners[2]), Some(owners[1]));
    assert_eq!(backends.next_listening_backend(owners[0]), Some(owners[1]));
    for index in 1..3 {
        assert!(backends.is_listening(owners[index]));
        let _: ThreadSettingsUpdateResponse = backends
            .session(owners[index])
            .unwrap()
            .request_handle()
            .request_typed(ClientRequest::ThreadSettingsUpdate {
                request_id: RequestId::Integer(900),
                params: ThreadSettingsUpdateParams {
                    thread_id: threads[index].to_string(),
                    effort: Some(ReasoningEffortConfig::Low),
                    ..Default::default()
                },
            })
            .await?;
    }
    let mut surviving = HashSet::new();
    for _ in 0..2 {
        let (owner, event) = time::timeout(
            Duration::from_secs(5),
            backends.next_event(owners[0], /*paused_backend*/ None),
        )
        .await?;
        assert_eq!(event.unwrap().backend_id, owner);
        surviving.insert(owner);
    }
    assert_eq!(surviving, HashSet::from([owners[1], owners[2]]));
    // EOF is reported once, and a later cancelled poll does not spin on the closed source.
    assert!(
        backends
            .next_event(owners[0], /*paused_backend*/ None)
            .now_or_never()
            .is_none()
    );

    let replacement = crate::start_app_server_for_picker(
        owners[0],
        &app.config,
        &AppServerTarget::Embedded,
        Vec::new(),
        LoaderOverrides::without_managed_config_for_tests(),
        Arc::clone(&app.environment_manager),
    )
    .await?;
    let reconnected_slot = backends.slot(owners[0]).unwrap();
    let previous = std::mem::replace(backends.session_at_mut(reconnected_slot), replacement);
    let _ = previous.shutdown().await;
    backends.resume_events(owners[0]);
    let thread = backends
        .session_at_mut(reconnected_slot)
        .start_thread(&app.config)
        .await?
        .session
        .thread_id;
    loop {
        let (owner, event) = time::timeout(
            Duration::from_secs(5),
            backends.next_event(owners[0], /*paused_backend*/ None),
        )
        .await?;
        assert_eq!(owner, owners[0]);
        if let codex_app_server_client::AppServerEvent::ServerNotification(notification) =
            event.unwrap().event
            && let ServerNotification::ThreadStarted(started) = *notification
        {
            assert_eq!(started.thread.id, thread.to_string());
            break;
        }
    }
    backends.shutdown().await?;
    for (index, proxy) in proxies.into_iter().enumerate() {
        if index == 0 {
            assert!(proxy.await.unwrap_err().is_cancelled());
        } else {
            proxy.await??;
        }
    }
    Ok(())
}
