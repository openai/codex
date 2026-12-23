//! Verify Daybreak selection, persistence, and per-turn access across model switches.

use super::*;
use crate::chatwidget::tests::helpers::set_test_model_catalog;
use crate::test_support::DAYBREAK_PROGRAMS;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::turn_input::CyberAccessProgram;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn daybreak_refusal_switch_changes_only_the_offered_thread_without_resending() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.config.model = Some("gpt-5.5".into());
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    let mut missing = started.session.clone();
    missing.thread_id = ThreadId::new();
    let missing_id = missing.thread_id;
    app.bind_thread_view(Some(missing_id));
    app.chat_widget.handle_thread_session_quiet(missing);
    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    let mut current = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    current.model = app.chat_widget.current_model().to_owned();
    let mut target = current.clone();
    target.model = "gpt-5.6-terra".into();
    target.model_specialty = None;
    target.show_in_picker = true;
    target.available_access_programs = Some(DAYBREAK_PROGRAMS.clone());
    let mut standard = DAYBREAK_PROGRAMS.clone();
    standard.cyber = vec![CyberAccessProgram::Standard];
    current.available_access_programs = Some(standard);
    set_test_model_catalog(&mut app.chat_widget, vec![current.clone(), target.clone()]);
    let defaults = recorded_params(&requests, "config/batchWrite");
    app.switch_to_daybreak_model(&mut server, thread_id, target.model.clone())
        .await;
    assert_eq!(app.chat_widget.current_model(), current.model);
    assert!(!app.chat_widget.daybreak_enabled);
    while events.try_recv().is_ok() {}
    app.switch_to_daybreak_model(&mut server, missing_id, target.model.clone())
        .await;
    assert!(next_history_message(&mut events).contains("Failed to read the thread"));
    assert_eq!(app.chat_widget.current_model(), current.model);
    assert!(!app.chat_widget.daybreak_enabled);

    app.bind_thread_view(Some(thread_id));
    app.chat_widget.handle_thread_session_quiet(started.session);
    app.switch_to_daybreak_model(&mut server, thread_id, target.model.clone())
        .await;
    assert_eq!(app.chat_widget.current_model(), target.model);
    assert_eq!(
        app.daybreak_program_for_turn(thread_id, &target.model),
        Ok(Some(CyberAccessProgram::DaybreakBlue))
    );
    assert_eq!(
        server
            .thread_read(thread_id, /*include_turns*/ false)
            .await?
            .daybreak_enabled,
        Some(true)
    );
    assert_eq!(recorded_params(&requests, "config/batchWrite"), defaults);
    assert!(recorded_params(&requests, "turn/start").is_empty());
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn daybreak_command_persists_and_confirms_each_selection() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let mut enabled_config = app.config.clone();
    enabled_config.daybreak_enabled = true;
    let startup = crate::app_server_session::start_thread_with_request_handle(
        server.request_handle(),
        &app.local_settings,
        enabled_config.clone(),
        crate::app_server_session::ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        server.thread_tool_transport(),
        crate::app_server_session::StartupLaunchChoices::default(),
    )
    .await?;
    assert!(startup.session.daybreak_enabled);
    enabled_config.ephemeral = true;
    let ephemeral = server.start_thread(&enabled_config).await?;
    assert!(ephemeral.session.daybreak_enabled);
    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts[0]["daybreakEnabled"], true);
    assert!(starts[1]["daybreakEnabled"].is_null());

    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.bind_thread_view(Some(thread_id));
    app.chat_widget.handle_thread_session_quiet(started.session);
    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    app.chat_widget.open_model_popup();
    let request_id = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .expect("model catalog request");
    let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    model.model = app.chat_widget.current_model().to_string();
    model.available_access_programs = Some(DAYBREAK_PROGRAMS.clone());
    let mut unsupported_model = model.clone();
    unsupported_model.model = "standard-only".into();
    unsupported_model.available_access_programs = Some(ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![CyberAccessProgram::Standard],
    });
    app.chat_widget
        .on_models_loaded(request_id, Ok(vec![model, unsupported_model]));
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));

    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut confirmations = Vec::new();
    for enabled in [true, false] {
        app.chat_widget.insert_str("/daybreak");
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Esc));
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        let selection = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::PersistDaybreakSelection { .. }))
            .expect("Daybreak selection event");
        app.handle_event(&mut tui, &mut server, selection).await?;
        confirmations.push(next_history_message(&mut events));
        assert_eq!(
            server
                .thread_read(thread_id, /*include_turns*/ false)
                .await?
                .daybreak_enabled,
            Some(enabled)
        );
        assert_eq!(app.config.daybreak_enabled, enabled);
        let writes = recorded_params(&requests, "config/batchWrite");
        let edit = &writes.last().expect("config write")["edits"][0];
        assert_eq!(edit["keyPath"], "daybreak");
        assert_eq!(edit["value"], enabled);
    }
    insta::assert_snapshot!("daybreak_toggle_confirmations", confirmations.join("\n\n"));

    // A compatible model elsewhere in the catalog must not enable this selection.
    let supported = app.chat_widget.current_model().to_owned();
    app.chat_widget.set_model("standard-only");
    let writes = recorded_params(&requests, "config/batchWrite");
    app.chat_widget.insert_str("/day");
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("/daybreak"));
    app.chat_widget.insert_str("break");
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    let selection = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, AppEvent::PersistDaybreakSelection { .. }))
        .expect("Daybreak selection event");
    app.handle_event(&mut tui, &mut server, selection).await?;
    insta::assert_snapshot!(
        next_history_message(&mut events),
        @"■ Daybreak is unavailable for standard-only."
    );
    assert_eq!(recorded_params(&requests, "config/batchWrite"), writes);
    assert_eq!(
        server
            .thread_read(thread_id, /*include_turns*/ false)
            .await?
            .daybreak_enabled,
        Some(false)
    );
    assert!(!app.chat_widget.daybreak_enabled);
    app.chat_widget.set_model("unlisted");
    assert_eq!(
        app.chat_widget.daybreak_enable_error().as_deref(),
        Some("Couldn’t verify Daybreak for unlisted.")
    );
    app.chat_widget.set_model(&supported);

    app.chat_widget.set_daybreak_enabled(/*enabled*/ true);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Esc));
    app.chat_widget
        .apply_external_edit("side prompt".to_string());
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    let turn = next_user_turn_op(&mut ops);
    let mut unsupported_turn = turn.clone();
    let Op::UserTurn { model, .. } = &mut unsupported_turn else {
        unreachable!("expected user turn");
    };
    *model = "standard-only".into();
    while events.try_recv().is_ok() {}
    app.submit_thread_op(&mut server, thread_id, unsupported_turn.clone())
        .await?;
    assert!(recorded_params(&requests, "turn/start").is_empty());
    assert!(next_history_message(&mut events).contains("Daybreak support for model standard-only"));

    app.chat_widget
        .set_side_conversation_active(/*active*/ true);
    app.submit_thread_op(&mut server, thread_id, turn.clone())
        .await?;
    app.chat_widget
        .set_side_conversation_active(/*active*/ false);
    app.submit_thread_op(&mut server, thread_id, turn.clone())
        .await?;
    let background_thread_id = server.start_thread(&app.config).await?.session.thread_id;
    app.threads.side_threads.insert(
        background_thread_id,
        crate::app::side::SideThreadState::new(thread_id),
    );
    app.submit_thread_op(&mut server, background_thread_id, turn.clone())
        .await?;
    let turns = recorded_params(&requests, "turn/start");
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["cyberAccessProgram"], "standard");
    assert_eq!(turns[1]["cyberAccessProgram"], "daybreakBlue");
    assert_eq!(turns[2]["cyberAccessProgram"], "standard");
    app.chat_widget
        .set_feature_enabled(Feature::CliDaybreak, /*enabled*/ false);
    for target in [thread_id, background_thread_id] {
        app.submit_thread_op(&mut server, target, turn.clone())
            .await?;
    }
    let turns = recorded_params(&requests, "turn/start");
    assert!(turns[3]["cyberAccessProgram"].is_null());
    assert!(turns[4]["cyberAccessProgram"].is_null());
    app.chat_widget
        .set_feature_enabled(Feature::CliDaybreak, /*enabled*/ true);
    app.chat_widget.set_daybreak_enabled(/*enabled*/ true);
    app.chat_widget
        .set_feature_enabled(Feature::ApiKeyCyberAccessPrograms, /*enabled*/ false);
    let mut models = app.chat_widget.model_catalog().models().to_vec();
    for (name, cyber) in [
        ("red", vec![CyberAccessProgram::DaybreakRed]),
        ("empty", vec![]),
    ] {
        models.push(ModelPreset {
            model: name.into(),
            available_access_programs: Some(ModelAccessPrograms {
                cyber,
                daybreak_availability: Default::default(),
                has_unknown_cyber_programs: false,
            }),
            ..models[0].clone()
        });
    }
    app.chat_widget.update_account_state(
        Some(crate::status::StatusAccountDisplay::ApiKey),
        /*plan_type*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
    );
    assert!(!app.chat_widget.daybreak_enabled);
    let request_id = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .last()
        .expect("account model refresh");
    // A switch during discovery must wait for the current account's catalog.
    app.chat_widget
        .set_feature_enabled(Feature::ApiKeyCyberAccessPrograms, /*enabled*/ true);
    app.chat_widget.set_daybreak_enabled(/*enabled*/ true);
    let original_model = app.chat_widget.current_model().to_owned();
    app.chat_widget.set_model("standard-only");
    assert!(app.chat_widget.daybreak_enabled_for_model("standard-only"));
    assert!(app.chat_widget.on_models_loaded(request_id, Ok(models)));
    assert!(!app.chat_widget.daybreak_enabled_for_model("standard-only"));
    let discovery_warning = next_history_message(&mut events);
    for model in ["red", "empty", "unlisted", &original_model] {
        app.chat_widget.set_model(model);
        assert!(app.chat_widget.daybreak_enabled_for_model(model));
    }
    for (cli_daybreak, api_key_cyber_access_programs, enabled) in [
        (false, false, true),
        (false, true, true),
        (true, false, true),
        (true, true, true),
        (true, true, false),
    ] {
        app.chat_widget
            .set_feature_enabled(Feature::CliDaybreak, cli_daybreak);
        app.chat_widget.set_feature_enabled(
            Feature::ApiKeyCyberAccessPrograms,
            api_key_cyber_access_programs,
        );
        app.chat_widget.set_daybreak_enabled(enabled);
        app.submit_thread_op(&mut server, thread_id, turn.clone())
            .await?;
    }
    let turns = recorded_params(&requests, "turn/start");
    assert_eq!(
        turns[5..]
            .iter()
            .map(|turn| turn["cyberAccessProgram"].as_str())
            .collect::<Vec<_>>(),
        vec![None, None, None, Some("daybreakBlue"), Some("standard")]
    );
    while events.try_recv().is_ok() {}

    let missing_thread_id = ThreadId::new();
    app.bind_thread_view(Some(missing_thread_id));
    assert!(
        !app.persist_daybreak_selection(&mut server, missing_thread_id, /*enabled*/ true)
            .await
    );
    assert!(next_history_message(&mut events).contains("Failed to read the thread"));
    assert!(!app.chat_widget.daybreak_enabled);
    assert!(!app.config.daybreak_enabled);

    app.bind_thread_view(Some(thread_id));
    app.persist_daybreak_selection(&mut server, thread_id, /*enabled*/ true)
        .await;
    assert!(next_history_message(&mut events).contains("Daybreak on"));
    let writes = recorded_params(&requests, "config/batchWrite");
    app.chat_widget.set_model("standard-only");
    let warning = next_history_message(&mut events);
    assert_eq!(warning, discovery_warning);
    insta::assert_snapshot!("daybreak_model_switch_warning", warning);
    let mut retry = app.chat_widget.safety_retry_turn(&unsupported_turn);
    app.submit_thread_op(&mut server, thread_id, unsupported_turn)
        .await?;
    assert!(!app.chat_widget.can_retry_turn_with_model("red", &retry));
    assert!(
        app.chat_widget
            .can_retry_turn_with_model(&original_model, &retry)
    );
    let Op::UserTurn { model, .. } = &mut retry else {
        unreachable!("expected user turn");
    };
    *model = original_model.clone();
    app.submit_thread_op(&mut server, thread_id, retry).await?;
    app.chat_widget.set_model(&original_model);
    assert_eq!(
        next_history_message(&mut events),
        format!("• Daybreak is back on for {original_model}.")
    );
    app.submit_thread_op(&mut server, thread_id, turn.clone())
        .await?;
    assert_eq!(
        recorded_params(&requests, "turn/start")[turns.len()..]
            .iter()
            .map(|turn| turn["cyberAccessProgram"].as_str())
            .collect::<Vec<_>>(),
        vec![Some("standard"), Some("standard"), Some("daybreakBlue")]
    );
    assert_eq!(recorded_params(&requests, "config/batchWrite"), writes);
    assert_eq!(
        server
            .thread_read(thread_id, /*include_turns*/ false)
            .await?
            .daybreak_enabled,
        Some(true)
    );
    assert!(app.config.daybreak_enabled);
    app.chat_widget.set_model("standard-only");
    app.persist_daybreak_selection(&mut server, thread_id, /*enabled*/ false)
        .await;
    app.chat_widget.set_model(&original_model);
    assert!(!app.chat_widget.daybreak_enabled_for_model(&original_model));
    app.chat_widget.set_model("red");
    while events.try_recv().is_ok() {}
    app.chat_widget
        .dispatch_command(crate::slash_command::SlashCommand::Daybreak);
    insta::assert_snapshot!(
        next_history_message(&mut events),
        @"• red requires Daybreak. Use /model to choose a model with Standard access."
    );
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::PersistDaybreakSelection { .. }))
    );
    let mut required_turn = turn;
    let Op::UserTurn { model, .. } = &mut required_turn else {
        unreachable!("expected user turn");
    };
    *model = "red".into();
    let before = recorded_params(&requests, "turn/start");
    app.chat_widget
        .set_side_conversation_active(/*active*/ true);
    app.submit_thread_op(&mut server, thread_id, required_turn.clone())
        .await?;
    insta::assert_snapshot!(
        next_history_message(&mut events),
        @"■ red requires Daybreak. Side chats need a model with Standard access."
    );
    app.chat_widget
        .set_side_conversation_active(/*active*/ false);
    app.submit_thread_op(&mut server, background_thread_id, required_turn.clone())
        .await?;
    assert_eq!(recorded_params(&requests, "turn/start"), before);
    app.submit_thread_op(&mut server, thread_id, required_turn)
        .await?;
    assert_eq!(
        recorded_params(&requests, "turn/start").last().unwrap()["cyberAccessProgram"],
        "daybreakRed"
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}
