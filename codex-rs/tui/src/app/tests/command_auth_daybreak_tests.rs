//! Command-auth catalog refresh must respect the connected server's forwarding gate.

use super::session_lifecycle_requests::recorded_params;
use super::session_lifecycle_requests::start_recording_app_server;
use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn loaded_threads_keep_their_own_model_access_metadata() -> Result<()> {
    let (mut app, mut tui, mut server, _events) =
        Box::pin(super::view_routing_tests::live_app()).await?;
    app.config.model_provider_id = "proxy".into();
    let provider = toml::from_str(crate::test_support::COMMAND_AUTH_PROXY)?;
    app.config.model_providers.insert("proxy".into(), provider);
    app.config.features.enable(Feature::CliDaybreak)?;
    app.config
        .features
        .enable(Feature::ApiKeyCyberAccessPrograms)?;
    let parent = ThreadId::new();
    let agent = ThreadId::new();
    app.bind_task_root(parent);
    for id in [parent, agent] {
        let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
        model.available_access_programs =
            (id == agent).then(|| crate::test_support::DAYBREAK_PROGRAMS.clone());
        let mut session = test_thread_session(id, app.config.cwd.to_path_buf());
        session.model_provider_id = "proxy".into();
        session.model.clone_from(&model.model);
        let mut widget = ChatWidget::new_with_app_event(ChatWidgetInit {
            model_catalog: Arc::new(ModelCatalog::new(vec![model], Some("proxy".into()))),
            requires_openai_auth: false,
            ..app.chatwidget_init_for_forked_or_resumed_thread(
                &mut tui,
                app.config.clone(),
                /*initial_user_message*/ None,
            )
        });
        widget.handle_thread_session(session);
        app.ensure_thread_channel(id);
        if id == parent {
            app.bind_thread_view(Some(id));
            app.model_catalog = widget.model_catalog();
            app.chat_widget = widget;
        } else {
            app.insert_attached_widget(app.thread_view_key(id), widget, app.task_root);
        }
    }

    for id in [agent, parent] {
        assert!(app.can_select_resident_view(id));
        app.show_resident_thread_view(&mut tui, &mut server, id)
            .await;
        let catalog = app.chat_widget.model_catalog();
        assert_eq!(
            catalog.models()[0].available_access_programs.is_some(),
            id == agent
        );
        assert!(Arc::ptr_eq(&catalog, &app.model_catalog));
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn command_auth_daybreak_refresh_respects_server_forwarding() -> Result<()> {
    for server_enabled in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            format!("[features]\napi_key_cyber_access_programs = {server_enabled}\n"),
        )?;
        app.config
            .features
            .set_enabled(Feature::ApiKeyCyberAccessPrograms, server_enabled)?;
        let (mut server, requests, proxy) = Box::pin(start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        ))
        .await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut session = server.start_thread(&app.config).await?.session;
        session.model_provider_id = "proxy".into();
        let thread_id = session.thread_id;
        let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
        model.model.clone_from(&session.model);
        model.available_access_programs = Some(crate::test_support::DAYBREAK_PROGRAMS.clone());

        // The previous thread advertised Daybreak, even if the destination opts out.
        let mut client = app.config.clone();
        client.cwd = session.cwd.to_abs_path()?;
        client.model_provider_id = "proxy".into();
        let provider = toml::from_str(crate::test_support::COMMAND_AUTH_PROXY)?;
        client.model_providers.insert("proxy".into(), provider);
        client.features.enable(Feature::CliDaybreak)?;
        client.features.enable(Feature::ApiKeyCyberAccessPrograms)?;
        app.chat_widget = ChatWidget::new_with_app_event(ChatWidgetInit {
            requires_openai_auth: false,
            model_catalog: Arc::new(ModelCatalog::new(vec![model.clone()], Some("proxy".into()))),
            ..app.chatwidget_init_for_forked_or_resumed_thread(
                &mut tui, client, /*initial_user_message*/ None,
            )
        });
        let mut previous = session.clone();
        previous.thread_id = ThreadId::new();
        app.chat_widget.handle_thread_session(previous);
        assert!(
            app.chat_widget.model_catalog().models()[0]
                .available_access_programs
                .is_some()
        );
        app.chat_widget
            .set_queue_autosend_suppressed(/*suppressed*/ true);
        assert!(app.chat_widget.queue_user_message_with_options(
            "queued prompt".into(),
            crate::bottom_pane::QueuedInputAction::Plain,
            Vec::new(),
        ));
        session.daybreak_enabled = true;
        app.bind_thread_view(Some(thread_id));
        let mut store =
            ThreadEventStore::new_with_session(/*capacity*/ 1, session, Vec::new());
        store.input_state = app.chat_widget.capture_thread_input_state();
        app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ true);
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            ["queued prompt"]
        );
        assert_eq!(
            app.chat_widget.model_catalog().models()[0].available_access_programs,
            None
        );

        // Supply the raw catalog, then wait for the real thread-scoped policy check.
        let request_id = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .last()
            .expect("thread switch must refresh the catalog");
        let loaded = AppEvent::ModelsLoaded {
            request_id,
            result: Ok(vec![model.clone()]),
        };
        Box::pin(app.handle_event(&mut tui, &mut server, loaded)).await?;
        let checked = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
            loop {
                let event = events.recv().await.expect("app event");
                if matches!(event, AppEvent::ApiKeyCompatModelsLoaded { .. }) {
                    break event;
                }
            }
        })
        .await?;
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            ["queued prompt"]
        );
        Box::pin(app.handle_event(&mut tui, &mut server, checked)).await?;
        if !server_enabled {
            model.available_access_programs = None;
        }
        assert_eq!(app.model_catalog.models(), &[model]);
        let turn = super::safety_buffering::next_user_turn_event(&mut events);
        Box::pin(app.submit_thread_op(&mut server, thread_id, turn)).await?;
        let turns = recorded_params(&requests, "turn/start");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["input"][0]["text"], "queued prompt");
        assert_eq!(
            turns[0]["cyberAccessProgram"],
            serde_json::json!(server_enabled.then_some("daybreakBlue"))
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}
