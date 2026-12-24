//! Voice startup rejection coverage without an audio device.

use super::*;
use crate::app::tests::session_lifecycle_requests::recorded_params;
use crate::app::tests::session_lifecycle_requests::start_recording_remote_app_server;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_voice_start_waits_off_ui_and_can_be_canceled() -> Result<()> {
    use crate::chatwidget::start_voice_attempt_for_test;
    use futures::FutureExt;

    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    let (client, mut requests, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 4);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let thread_id = ThreadId::new();
    let cloud = server.backend_id();
    app.backend_registry.observe(cloud, thread_id);
    app.bind_thread_view(Some(thread_id));
    app.configure_test_thread_quiet(thread_id);
    start_voice_attempt_for_test(&mut app.chat_widget, thread_id, /*attempt_id*/ 1);
    while ops.try_recv().is_ok() {}
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let created = AppEvent::RealtimeCallCreated {
        thread_id,
        attempt_id: 1,
        result: Ok(crate::realtime_call::CreatedCall {
            live_call: None,
            call_id: "rtc_fixture".into(),
            voice_session_id: uuid::Uuid::new_v4(),
            answer_sdp: String::from("v=0\r\n").into(),
        }),
    };
    Box::pin(app.handle_event(&mut tui, &mut server, created))
        .now_or_never()
        .expect("the UI must not wait for the Cloud start response")?;
    let mut start = requests.try_recv().expect("Cloud start request");
    assert!(matches!(
        start.operation,
        codex_app_server_client::CloudOperation::Request(request)
            if matches!(&*request, codex_app_server_protocol::ClientRequest::ThreadRealtimeStart { params, .. }
                if params.thread_id == thread_id.to_string()
                    && params.client_managed_handoffs == Some(false))
    ));
    app.chat_widget.stop_realtime_conversation();
    let stop = AppEvent::CodexOp(ops.try_recv()?);
    assert_eq!(app.voice_backend_for_event(&stop), Some(cloud));
    Box::pin(app.handle_event(&mut tui, &mut server, stop))
        .now_or_never()
        .expect("the UI must not wait for the Cloud stop response")?;
    let stop = requests.try_recv().expect("Cloud stop queued behind start");
    assert!(matches!(
        stop.operation,
        codex_app_server_client::CloudOperation::Request(request)
            if matches!(&*request, codex_app_server_protocol::ClientRequest::ThreadRealtimeStop { params, .. }
                if params.thread_id == thread_id.to_string())
    ));
    assert!(!start.response.is_closed());
    assert_eq!(
        app.chat_widget.reset_realtime_conversation(),
        Some(thread_id)
    );
    start.response.closed().await;

    start_voice_attempt_for_test(&mut app.chat_widget, thread_id, /*attempt_id*/ 2);
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::CloudRealtimeAttached {
            thread_id,
            attempt_id: 1,
            result: Err(color_eyre::eyre::eyre!("old start failed")),
        },
    ))
    .await?;
    assert!(
        app.chat_widget
            .is_starting_realtime_attempt(thread_id, /*attempt_id*/ 2)
    );
    Ok(())
}

#[tokio::test]
async fn rejected_voice_start_does_not_leave_local_capture_active() -> Result<()> {
    for replay_only in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let (mut app_server, requests, proxy) =
            start_recording_remote_app_server(&app.config).await?;
        let thread_id = ThreadId::new();
        app.configure_test_thread_quiet(thread_id);
        crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, thread_id);
        assert!(app.chat_widget.may_receive_realtime_transcripts());
        if replay_only {
            app.app_server_target = AppServerTarget::Remote {
                endpoint: crate::resolve_remote_addr("ws://127.0.0.1:9")?,
            };
            app.bind_thread_view(Some(thread_id));
            app.ensure_thread_channel(thread_id).mark_replay_only();
            assert!(app.thread_unavailable(thread_id));
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        Box::pin(app.handle_event(
            &mut tui,
            &mut app_server,
            AppEvent::CodexOp(Op::RealtimeConversationStart {
                thread_id,
                attempt_id: 1,
                offer_sdp: String::from("v=0\r\n").into(),
            }),
        ))
        .await?;

        assert!(!app.chat_widget.may_receive_realtime_transcripts());
        assert!(recorded_params(&requests, "thread/realtime/start").is_empty());
        let rendered = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => Some(
                    cell.display_lines(/*width*/ 80)
                        .into_iter()
                        .map(|line| line.to_string())
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if replay_only {
            insta::assert_snapshot!("rejected_voice_start_replay_only", rendered);
        } else {
            insta::assert_snapshot!("rejected_voice_start_no_active_thread", rendered);
        }
        app_server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn rejected_voice_stop_clears_the_owned_session() -> Result<()> {
    for replay_only in [false, true] {
        let (mut app, _events, _ops) = make_test_app_with_channels().await;
        let (mut app_server, requests, proxy) =
            start_recording_remote_app_server(&app.config).await?;
        let thread_id = ThreadId::new();
        app.configure_test_thread_quiet(thread_id);
        crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, thread_id);
        if replay_only {
            app.app_server_target = AppServerTarget::Remote {
                endpoint: crate::resolve_remote_addr("ws://127.0.0.1:9")?,
            };
            app.bind_thread_view(Some(thread_id));
            app.ensure_thread_channel(thread_id).mark_replay_only();
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        Box::pin(app.handle_event(
            &mut tui,
            &mut app_server,
            AppEvent::CodexOp(Op::RealtimeConversationStop { thread_id }),
        ))
        .await?;

        assert!(!app.chat_widget.may_receive_realtime_transcripts());
        assert!(recorded_params(&requests, "thread/realtime/stop").is_empty());
        app_server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn background_voice_closes_with_its_owner_not_the_visible_thread() -> Result<()> {
    for (owner_closed, background_backend) in [(false, false), (true, false), (true, true)] {
        let (mut app, _events, mut ops) = make_test_app_with_channels().await;
        let owner = ThreadId::new();
        let visible = ThreadId::new();
        crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, owner);
        let (replacement, _, _, _) =
            crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
        app.replace_chat_widget(replacement);
        app.configure_test_thread_quiet(visible);
        app.bind_thread_view(Some(visible));
        let closed = if owner_closed { owner } else { visible };
        let notification = thread_closed_notification(closed);
        if background_backend {
            let source = crate::start_embedded_app_server_for_picker(&app.config).await?;
            app.handle_polled_backend_event(
                &source,
                crate::app_server_session::AppServerSessionEvent {
                    backend_id: source.backend_id(),
                    event: codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
                        notification,
                    )),
                },
            )
            .await;
            source.shutdown().await?;
        } else {
            app.enqueue_thread_notification(closed, notification)
                .await?;
        }
        assert_eq!(app.chat_widget.thread_id(), Some(visible));
        assert_eq!(
            app.voice_owner_thread_id(),
            (!owner_closed).then_some(owner)
        );
        assert!(ops.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test]
async fn stopped_cloud_voice_replays_a_caption_queued_before_unsubscribe() -> Result<()> {
    use codex_app_server_protocol::ThreadRealtimeClosedNotification;
    use codex_app_server_protocol::ThreadRealtimeTranscriptDoneNotification;

    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let (mut source, requests, proxy) = start_recording_remote_app_server(&app.config).await?;
    let started = source.start_thread(&app.config).await?;
    let thread = started.session.thread_id;
    app.bind_test_backend(source.backend_id());
    app.ensure_thread_channel(thread).backend_id = Some(source.backend_id());
    app.backend_registry.observe(source.backend_id(), thread);
    app.chat_widget.pending_cloud_turn_settings = Some(Default::default());
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, thread);
    let _attaching = app.chat_widget.begin_cloud_realtime_attachment();
    app.chat_widget.stop_realtime_conversation();
    app.chat_widget.handle_server_notification(
        ServerNotification::ThreadRealtimeClosed(ThreadRealtimeClosedNotification {
            thread_id: thread.to_string(),
            reason: Some("requested".into()),
        }),
        /*replay_kind*/ None,
    );
    let caption = |role: &str, text: &str| {
        ServerNotification::ThreadRealtimeTranscriptDone(ThreadRealtimeTranscriptDoneNotification {
            thread_id: thread.to_string(),
            role: role.into(),
            text: text.into(),
        })
    };
    app.chat_widget
        .handle_server_notification(caption("user", "user final"), /*replay_kind*/ None);
    assert_eq!(app.voice_owner_thread_id(), None);
    let (local_widget, _, _, _) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    let local = crate::backend_id::BackendId::new();
    app.detach_current_thread_for_navigation(&mut source, Some(local.thread(ThreadId::new())))
        .await;
    assert_eq!(
        recorded_params(&requests, "thread/unsubscribe"),
        vec![serde_json::json!({"threadId": thread.to_string()})]
    );
    app.replace_chat_widget(local_widget);
    assert!(app.background_voice.is_none());
    let queued = Box::new(caption("assistant", "last words from Cloud"));
    app.bind_test_backend(local);
    app.handle_polled_backend_event(
        &source,
        crate::app_server_session::AppServerSessionEvent {
            backend_id: source.backend_id(),
            event: codex_app_server_client::AppServerEvent::ServerNotification(queued),
        },
    )
    .await;
    // A retained Local task resets once before binding Cloud, then again on resume.
    app.reset_thread_event_state_for(Some(source.backend_id().thread(thread)))
        .await;
    app.bind_test_backend(source.backend_id());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started,
        session_lifecycle::ThreadAttachPresentation::SessionLineageAfterClear,
        /*initial_user_message*/ None,
    )
    .await?;
    let records = app.chat_widget.realtime_transcript_cells_for_replay();
    let cells = app.chat_widget.take_realtime_transcript_history();
    for text in ["user final", "last words from Cloud"] {
        assert!(records.iter().any(|r| r.text == text && r.complete));
    }
    let rendered = cells
        .iter()
        .flat_map(|cell| cell.transcript_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(rendered.trim(), @"› user final\n\n• last words from Cloud");
    source.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn local_thread_removal_and_direct_voice_stop_use_their_respective_backends() -> Result<()> {
    let (mut app, _, _) = make_test_app_with_channels().await;
    let (mut local, local_requests, local_proxy) =
        start_recording_remote_app_server(&app.config).await?;
    let (parked, parked_requests, parked_proxy) =
        start_recording_remote_app_server(&app.config).await?;
    let owner = ThreadId::new();
    assert_ne!(local.backend_id(), parked.backend_id());
    app.backend_registry.connect(&parked);
    app.backend_registry.observe(parked.backend_id(), owner);
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, owner);
    let (visible, _, _, _) = crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    app.replace_chat_widget(visible);

    app.stop_voice_for_removed_thread(&mut local, ThreadId::new())
        .await?;
    assert!(recorded_params(&local_requests, "thread/read").is_empty());
    assert!(recorded_params(&parked_requests, "thread/realtime/stop").is_empty());
    assert_eq!(app.voice_owner_thread_id(), Some(owner));

    app.stop_realtime_conversation(&mut local).await;
    assert_eq!(app.voice_owner_thread_id(), None);
    assert!(recorded_params(&local_requests, "thread/realtime/stop").is_empty());
    assert_eq!(
        recorded_params(&parked_requests, "thread/realtime/stop"),
        vec![serde_json::json!({"threadId": owner.to_string()})],
    );

    local.shutdown().await?;
    parked.shutdown().await?;
    local_proxy.await??;
    parked_proxy.await??;
    Ok(())
}

#[tokio::test]
async fn lifecycle_actions_stop_parked_voice_before_removing_owner() -> Result<()> {
    use crate::app_event::AgentsOverviewAction;
    for (action, slash_command) in [
        (AgentsOverviewAction::Archive, false),
        (AgentsOverviewAction::Delete, false),
        (AgentsOverviewAction::Archive, true),
        (AgentsOverviewAction::Delete, true),
    ] {
        let (mut app, _, _) = make_test_app_with_channels().await;
        let (mut server, requests, proxy) = start_recording_remote_app_server(&app.config).await?;
        let started = server.start_thread(&app.config).await?;
        let root = started.session.thread_id;
        let owner = if slash_command {
            ThreadId::from_string(
                &app_test_support::create_fake_parented_rollout_with_source(
                    &app.config.codex_home,
                    "2026-09-22T12-01-00",
                    "2026-09-22T12:01:00Z",
                    "Voice child",
                    Some(&app.config.model_provider_id),
                    /*git_info*/ None,
                    codex_protocol::protocol::SessionSource::SubAgent(
                        codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                            parent_thread_id: root,
                            depth: 1,
                            agent_path: None,
                            agent_nickname: None,
                            agent_role: None,
                        },
                    ),
                    codex_protocol::SessionId::from(root),
                    root,
                )
                .expect("materialize child session"),
            )?
        } else {
            root
        };
        crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, owner);
        let (replacement, _, _, _) =
            crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
        app.replace_chat_widget(replacement);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.pause_events();
        if slash_command {
            Box::pin(server.resume_thread(
                &app.local_settings,
                app.config.clone(),
                owner,
                crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
            ))
            .await?;
            app.bind_thread_view(Some(root));
            app.app_server_target = AppServerTarget::Remote {
                endpoint: crate::resolve_remote_addr("ws://127.0.0.1:9")?,
            };
            match action {
                AgentsOverviewAction::Archive => {
                    Box::pin(app.archive_current_thread(&mut tui, &mut server)).await?;
                    app.threads
                        .overview
                        .pending_archives
                        .remove(&server.backend_id().thread(root))
                        .expect("archive started")
                        .outcome
                        .await?
                        .expect("archive succeeded");
                }
                AgentsOverviewAction::Delete => {
                    Box::pin(app.delete_current_thread(&mut tui, &mut server)).await?;
                }
            }
        } else {
            Box::pin(app.run_agents_overview_action(&mut tui, &mut server, owner, action)).await?;
            assert_eq!(app.voice_owner_thread_id(), None);
            app.drain_archives(&mut tui, &mut server).await?;
        }
        assert_eq!(app.voice_owner_thread_id(), None);
        assert_eq!(
            recorded_params(&requests, "thread/realtime/stop"),
            vec![serde_json::json!({"threadId": owner.to_string()})]
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn voice_mute_shortcut_reaches_the_active_widget() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, ThreadId::new());
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.handle_tui_event(
        &mut tui,
        &mut server,
        tui::TuiEvent::Key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE)),
    )
    .await?;
    // The fixture has no microphone handle, so reaching mute reports that limitation.
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event, AppEvent::InsertHistoryCell(cell) if cell.display_lines(/*width*/ 80)
            .iter().any(|line| line.to_string().contains("Start voice mode before muting")))
    }));
    server.shutdown().await?;
    Ok(())
}
