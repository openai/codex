use super::*;
use crate::collaboration_modes;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::CloudOperation;
use codex_app_server_client::CloudUserMessageReceipt;
use codex_config::LoaderOverrides;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use crossterm::event::KeyCode;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn session_model_selection_preserves_defaults_and_updates_active_thread() -> Result<()> {
    for mode in [ModeKind::Default, ModeKind::Plan] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.config.model = Some("gpt-5.5".into());
        app.config.model_reasoning_effort = Some(ReasoningEffortConfig::Medium);
        app.config.plan_mode_reasoning_effort = Some(ReasoningEffortConfig::Low);
        let config_path = app.config.codex_home.join("config.toml");
        let original = "# My defaults\nmodel = 'gpt-5.5'\nmodel_reasoning_effort = 'medium'\nplan_mode_reasoning_effort = 'low'\n";
        std::fs::write(&config_path, original)?;
        let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let started = server.start_thread(&app.config).await?;
        let thread_id = started.session.thread_id;
        app.enqueue_primary_thread_session(started.session, started.turns)
            .await?;
        app.chat_widget
            .set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
        if mode == ModeKind::Plan {
            let mask = collaboration_modes::plan_mask(app.model_catalog.as_ref()).unwrap();
            app.chat_widget.set_collaboration_mask(mask);
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        for effort in [
            ReasoningEffortConfig::High,
            ReasoningEffortConfig::Ultra,
            ReasoningEffortConfig::Max,
        ] {
            while events.try_recv().is_ok() {}
            let command = match effort {
                ReasoningEffortConfig::High => {
                    "/model gpt-5.6-terra --reasoning high --speed=standard".into()
                }
                ReasoningEffortConfig::Ultra => "/model --reasoning=ultra".into(),
                ReasoningEffortConfig::Max => "/model --reasoning max".into(),
                _ => unreachable!(),
            };
            app.chat_widget.apply_external_edit(command);
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            let mut messages = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let AppEvent::InsertHistoryCell(cell) = &event {
                    messages.push(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)));
                }
                Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            }
            let settings = next_thread_settings_updated(&mut server, thread_id).await;
            assert_eq!(
                (
                    settings.thread_settings.model.as_str(),
                    settings.thread_settings.effort.clone(),
                    settings.thread_settings.service_tier.as_deref(),
                ),
                ("gpt-5.6-terra", Some(effort.clone()), Some("default"))
            );
            if mode == ModeKind::Default && effort == ReasoningEffortConfig::High {
                for command in [
                    "/model gpt-5.6-terra fast",
                    "/model gpt-5.6-terra --speeed=fast",
                    "/model gpt-5.6-terra --reasoning=invalid",
                    "/model --speed",
                    "/model --reasoning=",
                    "/model --reasoning --speed=standard",
                    "/model --speed=fast --speed standard",
                ] {
                    app.chat_widget.apply_external_edit(command.into());
                    app.chat_widget.handle_key_event(KeyCode::Esc.into());
                    app.chat_widget.handle_key_event(KeyCode::Enter.into());
                }
                while let Ok(event) = events.try_recv() {
                    assert!(!matches!(
                        event,
                        AppEvent::SelectSessionModel { .. }
                            | AppEvent::AstraSelectedFromModelPicker { .. }
                    ));
                    if let AppEvent::InsertHistoryCell(cell) = &event {
                        messages.push(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)));
                    }
                    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
                }
                insta::assert_snapshot!("session_only_model_confirmation", messages.join("\n"));
            }
            app.enqueue_thread_notification(
                thread_id,
                ServerNotification::ThreadSettingsUpdated(settings),
            )
            .await?;
            assert_eq!(
                (
                    app.chat_widget.current_model(),
                    app.chat_widget.current_reasoning_effort()
                ),
                ("gpt-5.6-terra", Some(effort))
            );
            assert_eq!(std::fs::read(&config_path)?, original.as_bytes());
        }
        let fresh = server.start_thread(&app.config).await?;
        assert_eq!(
            (fresh.session.model.as_str(), fresh.session.reasoning_effort),
            ("gpt-5.5", Some(ReasoningEffortConfig::Medium))
        );
        assert_eq!(
            app.config.plan_mode_reasoning_effort,
            Some(ReasoningEffortConfig::Low)
        );
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn standard_speed_selection_falls_back_for_older_app_servers() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    app.config.service_tier = Some("flex".into());
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let started = server.start_thread(&app.config).await?;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.chat_widget.set_service_tier(Some("flex".into()));
    server.thread_settings_update_supported = false;
    while events.try_recv().is_ok() {}
    while ops.try_recv().is_ok() {}

    app.select_session_model(
        &mut server,
        "gpt-5.6-terra".into(),
        Some(ReasoningEffortConfig::High),
        Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.into()),
        super::super::model_defaults::ModelSelectionScope::Session,
    )
    .await;

    assert_eq!(
        app.chat_widget.current_service_tier(),
        Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE)
    );
    assert_eq!(app.config.service_tier.as_deref(), Some("flex"));
    app.chat_widget.apply_external_edit("continue".into());
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert_matches!(
        next_user_turn_op(&mut ops),
        Op::UserTurn { service_tier, .. }
            if service_tier == Some(Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.into()))
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cloud_ultrafast_toggle_updates_the_conversation_on_admission() -> Result<()> {
    for (current, expected) in [
        (None, "ultrafast"),
        (Some("default"), "ultrafast"),
        (Some("ultrafast"), "default"),
    ] {
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let thread_id = ThreadId::new();
        let mut session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
        session.service_tier = current.map(str::to_owned);
        app.configure_test_session(session);
        app.bind_thread_view(Some(thread_id));
        app.config.service_tier = Some("flex".into());
        let (client, mut commands, _server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        app.app_server_target = crate::AppServerTarget::Cloud;
        app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
        app.chat_widget
            .set_feature_enabled(Feature::FastMode, /*enabled*/ false);
        app.chat_widget
            .set_feature_enabled(Feature::UltrafastMode, /*enabled*/ true);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        while events.try_recv().is_ok() {}
        app.chat_widget.open_model_popup();
        let request_id = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .expect("Cloud catalog request");
        let mut model = app.model_catalog.models()[0].clone();
        model.model = app.chat_widget.current_model().to_owned();
        app.chat_widget.local_settings.tui.terminal_title = Some(vec!["fast-mode".into()]);
        model.default_service_tier = Some("ultrafast".into());
        model.service_tiers = vec![codex_protocol::openai_models::ModelServiceTier {
            id: "ultrafast".into(),
            name: "Ultrafast".into(),
            description: String::new(),
        }];
        assert!(
            app.chat_widget
                .on_models_loaded(request_id, Ok(vec![model]))
        );
        if current.is_none() {
            insta::assert_snapshot!(app.chat_widget.last_terminal_title.as_deref().unwrap(), @"Standard");
        }
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        while events.try_recv().is_ok() {}

        app.chat_widget.apply_external_edit("/ultrafast".into());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        if !app.chat_widget.composer_text_with_pending().is_empty() {
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
        }
        assert_eq!(app.chat_widget.composer_text_with_pending(), "");
        let event = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::ToggleCloudServiceTier { .. }))
            .expect("Cloud service tier toggle");
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        assert!(commands.try_recv().is_err());
        assert_eq!(app.chat_widget.current_service_tier(), current);

        let messages = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if expected == "ultrafast" {
            insta::allow_duplicates! {
                insta::assert_snapshot!(messages.join("\n"), @"• Selected ultrafast speed for the next new turn in this conversation");
            }
        } else {
            insta::assert_snapshot!(messages.join("\n"), @"• Selected standard speed for the next new turn in this conversation");
        }

        app.chat_widget.apply_external_edit("continue".into());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let op = next_user_turn_op(&mut ops);
        let admit = async {
            let command = commands.recv().await.expect("native admission request");
            let CloudOperation::SubmitUserMessage(params) = command.operation else {
                panic!("expected native admission");
            };
            assert_eq!(
                (params.model, params.effort, params.service_tier),
                (None, None, Some(Some(expected.into()))),
            );
            let turn = test_turn("cloud-turn", TurnStatus::InProgress, Vec::new());
            let receipt = serde_json::to_value(CloudUserMessageReceipt::Started(turn)).unwrap();
            command.response.send(Ok(Ok(receipt))).unwrap();
        };
        let (result, ()) = tokio::join!(
            Box::pin(super::super::user_turn_submission::try_submit_user_turn(
                &mut app,
                &mut server,
                thread_id,
                &op,
            )),
            admit,
        );
        assert!(result?);
        assert_eq!(
            (
                app.chat_widget.current_service_tier(),
                app.config.service_tier.as_deref()
            ),
            (Some(expected), Some("flex")),
        );
    }
    Ok(())
}

#[tokio::test]
async fn cloud_speed_tracks_the_model_staged_for_the_next_turn() -> Result<()> {
    for (initial, selected, expected_tier) in [
        (
            "standard-model",
            "fast-model",
            Some(Some("ultrafast".into())),
        ),
        ("fast-model", "standard-model", None),
    ] {
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let (client, mut commands, _server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            crate::ThreadParamsMode::Cloud,
        );
        app.app_server_target = crate::AppServerTarget::Cloud;
        app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
        let thread_id = ThreadId::new();
        let mut session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
        session.model = initial.into();
        if initial == "fast-model" {
            session.service_tier = Some("fast".into());
        }
        app.configure_test_session(session);
        app.bind_thread_view(Some(thread_id));
        app.chat_widget
            .set_feature_enabled(Feature::UltrafastMode, /*enabled*/ true);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        app.chat_widget.open_model_popup();
        let request_id = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .expect("Cloud catalog request");
        let mut standard = app.model_catalog.models()[0].clone();
        standard.id = "standard-model".into();
        standard.model = standard.id.clone();
        standard.display_name = "Standard model".into();
        standard.model_specialty = None;
        standard.default_service_tier = None;
        standard.service_tiers.clear();
        let mut fast = standard.clone();
        fast.id = "fast-model".into();
        fast.model = fast.id.clone();
        fast.service_tiers = [("priority", "Fast"), ("ultrafast", "Ultrafast")]
            .map(
                |(id, name)| codex_protocol::openai_models::ModelServiceTier {
                    id: id.into(),
                    name: name.into(),
                    description: String::new(),
                },
            )
            .into();
        let event = AppEvent::ModelsLoaded {
            request_id,
            result: Ok(vec![standard, fast]),
        };
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        while events.try_recv().is_ok() {}

        let select_model = || AppEvent::ApplyModelSelection {
            model: selected.into(),
            effort: None,
        };
        if selected == "fast-model" {
            Box::pin(app.handle_event(&mut tui, &mut server, select_model())).await?;
        }
        app.chat_widget.apply_external_edit("/ultrafast".into());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        if !app.chat_widget.composer_text_with_pending().is_empty() {
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
        }
        let event = std::iter::from_fn(|| events.try_recv().ok())
            .find(|event| matches!(event, AppEvent::ToggleCloudServiceTier { .. }))
            .expect("Cloud service tier toggle");
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        if selected == "standard-model" {
            app.chat_widget.setup_status_line(
                vec![
                    crate::bottom_pane::StatusLineItem::ModelWithReasoning,
                    crate::bottom_pane::StatusLineItem::FastMode,
                ],
                /*use_theme_colors*/ false,
            );
            Box::pin(app.handle_event(&mut tui, &mut server, select_model())).await?;
            insta::assert_snapshot!(app.chat_widget.status_line_text().unwrap(), @"Standard model default · Fast");
            let state = serde_json::to_value(app.chat_widget.statusline_state())?;
            let model = &state["thread"]["model"];
            assert_eq!(model["id"], selected);
            assert!(model.get("service_tier").is_none());
            assert!(model.get("service_tier_display_name").is_none());
            let warning = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    AppEvent::InsertHistoryCell(cell) => {
                        Some(lines_to_single_string(
                            &cell.transcript_lines(/*width*/ 120),
                        ))
                    }
                    _ => None,
                })
                .find(|line| line.contains("Cleared the pending speed change."))
                .expect("speed warning before submission");
            insta::assert_snapshot!(warning, @"⚠ standard-model does not support ultrafast speed. Cleared the pending speed change.");
        }

        assert!(commands.try_recv().is_err());
        assert!(app.chat_widget.cloud_picker_selection.is_none());
        app.chat_widget.apply_external_edit("continue".into());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let op = next_user_turn_op(&mut ops);
        let admit = async {
            let command = commands.recv().await.expect("native admission request");
            let CloudOperation::SubmitUserMessage(params) = command.operation else {
                panic!("expected native admission");
            };
            assert_eq!(
                (params.model.as_deref(), params.service_tier),
                (Some(selected), expected_tier)
            );
            let turn = test_turn("cloud-turn", TurnStatus::InProgress, Vec::new());
            let receipt = serde_json::to_value(CloudUserMessageReceipt::Started(turn)).unwrap();
            command.response.send(Ok(Ok(receipt))).unwrap();
        };
        let submit = Box::pin(super::super::user_turn_submission::try_submit_user_turn(
            &mut app,
            &mut server,
            thread_id,
            &op,
        ));
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(submit, admit)
        })
        .await?;
        assert!(result?);
        let state = serde_json::to_value(app.chat_widget.statusline_state())?;
        let model = &state["thread"]["model"];
        assert_eq!(model["id"], selected);
        if selected == "standard-model" {
            assert!(model.get("service_tier").is_none());
            assert!(model.get("service_tier_display_name").is_none());
        } else {
            assert_eq!(model["service_tier"], "ultrafast");
            assert_eq!(model["service_tier_display_name"], "Ultrafast");
        }
    }
    Ok(())
}

fn status_model_row(
    app: &mut App,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> String {
    while events.try_recv().is_ok() {}
    app.chat_widget
        .dispatch_command(crate::slash_command::SlashCommand::Status);
    let status = render_bottom_popup(&app.chat_widget, /*width*/ 120);
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    status
        .lines()
        .find_map(|line| line.split_once("Model:"))
        .expect("model row in /status")
        .1
        .trim()
        .trim_end_matches('│')
        .trim_end()
        .to_owned()
}

#[tokio::test]
async fn cloud_picker_saves_shared_defaults_for_new_threads() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let path = app.config.codex_home.join("config.toml");
    let mut local = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let (client, mut commands, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let mut server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.app_server_target = crate::AppServerTarget::Cloud;
    app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
    let thread_id = ThreadId::new();
    app.configure_test_thread(thread_id);
    app.bind_thread_view(Some(thread_id));
    let model = "gpt-5.6-terra";
    let pick = || AppEvent::ApplyModelSelection {
        model: "gpt-5.5".into(),
        effort: Some(ReasoningEffortConfig::High),
    };
    let system = path.with_file_name("system.toml");
    app.loader_overrides.system_config_path = Some(system.clone());
    let custom = "model = 'private-model'";
    std::fs::write(&path, custom)?;
    let mut messages = Vec::new();
    let ollama = "model_provider = 'ollama'";
    for setting in ["openai_base_url = 'https://private.invalid/v1'", ollama] {
        std::fs::write(&system, setting)?;
        while events.try_recv().is_ok() {}
        Box::pin(app.handle_event(&mut tui, &mut server, pick())).await?;
        assert_eq!(std::fs::read_to_string(&path)?, custom);
        messages.push(next_history_message(&mut events));
    }
    let project = tempfile::tempdir()?;
    app.backend_preference_context.local_cwd = Some(project.path().to_owned());
    let dir = project.path().join(".codex");
    std::fs::create_dir(&dir)?;
    std::fs::write(dir.join("config.toml"), format!("model = '{model}'"))?;
    let key = codex_config::loader::project_trust_key(project.path());
    let trusted = format!("{ollama}\n[projects.{key:?}]\ntrust_level = 'trusted'");
    std::fs::write(&system, trusted)?;
    let openai = "model_provider = 'openai'\nplan_mode_reasoning_effort = 'low'\n";
    std::fs::write(&path, openai)?;
    app.harness_overrides.model = Some(model.into());
    for event in [
        pick(),
        pick(),
        AppEvent::SelectSessionModel {
            model: model.into(),
            effort: Some(ReasoningEffortConfig::Medium),
            service_tier: None,
        },
        AppEvent::ApplyAdvancedReasoning {
            model: model.into(),
            effort: ReasoningEffortConfig::Ultra,
        },
    ] {
        while events.try_recv().is_ok() {}
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        messages.push(next_history_message(&mut events));
        app.harness_overrides.model = None;
    }
    insta::assert_snapshot!(messages.join("\n"), @r"
    • Local uses a custom provider or endpoint. Kept its saved default.
    • Local uses a custom provider or endpoint. Kept its saved default.
    • Saved gpt-5.5 high as your default. Your model flag takes priority on /new.
    • Saved gpt-5.5 high as your default. Local settings override it here.
    • Model changed to gpt-5.6-terra medium for this session only
    • Saved gpt-5.6-terra high as your default (ultra this session).
    ");
    let state = serde_json::to_value(app.chat_widget.statusline_state())?;
    assert_eq!(state["thread"]["model"]["reasoning_level"], "ultra");
    assert!(commands.try_recv().is_err());
    let expected = format!("{openai}model = '{model}'\nmodel_reasoning_effort = 'high'");
    let saved: toml::Table = toml::from_str(&std::fs::read_to_string(&path)?)?;
    assert_eq!(saved, toml::from_str::<toml::Table>(&expected)?);
    app.app_server_target = crate::AppServerTarget::Embedded;
    let (config, _, _) = Box::pin(app.load_new_session_config(&local)).await?;
    let fresh = local.start_thread(&config).await?;
    assert_eq!(
        (fresh.session.model.as_str(), fresh.session.reasoning_effort),
        (model, Some(ReasoningEffortConfig::High))
    );
    local.shutdown().await?;
    Ok(())
}

fn assert_model_suggestion(app: &mut App, expected: &str) {
    app.chat_widget.apply_external_edit("/m".into());
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    assert!(
        popup.contains(&format!("{expected} · choose model")),
        "{popup}"
    );
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    app.chat_widget.apply_external_edit(String::new());
}

#[tokio::test]
async fn cloud_account_update_clears_accepted_model_from_slash_menu() {
    use crate::app_server_session::user_message_submission::CloudModelSelection;
    use codex_app_server_client::AppServerEvent;
    use codex_app_server_protocol::AccountUpdatedNotification;

    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.configure_test_thread(thread_id);
    app.bind_thread_view(Some(thread_id));
    let (client, _commands, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Cloud,
    );
    app.app_server_target = crate::AppServerTarget::Cloud;
    app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
    app.chat_widget.cloud_picker_selection = Some(CloudModelSelection {
        model: "accepted-cloud-model".into(),
        effort: None,
    });
    app.chat_widget.sync_model_commands();
    assert_model_suggestion(&mut app, "accepted-cloud-model");

    app.handle_app_server_event(
        &server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::AccountUpdated(
            AccountUpdatedNotification {
                reason: None,
                auth_mode: None,
                plan_type: None,
            },
        ))),
    )
    .await;

    assert!(app.chat_widget.cloud_picker_selection.is_none());
    let expected = app.chat_widget.model_display_name().to_owned();
    assert_model_suggestion(&mut app, &expected);
}

#[tokio::test]
async fn cloud_model_selection_is_displayed_before_native_admission() -> Result<()> {
    let turn = test_turn("cloud-turn", TurnStatus::InProgress, Vec::new());
    for receipt in [
        Ok(CloudUserMessageReceipt::Started(turn.clone())),
        Ok(CloudUserMessageReceipt::Steered(turn)),
        Err(codex_app_server_protocol::JSONRPCErrorError {
            code: -32602,
            message: "Cloud reply attachment failed local preflight".into(),
            data: None,
        }),
        Err(codex_app_server_protocol::JSONRPCErrorError {
            code: -32000,
            message: "Native mutation outcome unknown".into(),
            data: None,
        }),
    ] {
        let admitted = receipt.is_ok();
        let steered = matches!(&receipt, Ok(CloudUserMessageReceipt::Steered(_)));
        let unconfirmed = receipt.as_ref().is_err_and(|error| error.code == -32000);
        let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
        let thread_id = ThreadId::new();
        app.configure_test_thread(thread_id);
        app.bind_thread_view(Some(thread_id));
        let original_model = app.chat_widget.current_model().to_string();
        let original_effort = app.chat_widget.current_reasoning_effort();
        let original_tier = app.chat_widget.current_service_tier().map(str::to_owned);
        let (client, mut commands, _server_events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            crate::app_server_session::ThreadParamsMode::Cloud,
        );
        let mut tui = crate::tui::test_support::make_test_tui()?;
        while events.try_recv().is_ok() {}

        app.app_server_target = crate::AppServerTarget::Cloud;
        app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
        app.chat_widget.setup_status_line(
            vec![crate::bottom_pane::StatusLineItem::ModelWithReasoning],
            /*use_theme_colors*/ false,
        );
        app.chat_widget
            .set_feature_enabled(Feature::UltrafastMode, /*enabled*/ true);
        app.chat_widget.open_model_popup();
        let request_id = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .expect("Cloud catalog request");
        let mut models = app.model_catalog.models().to_vec();
        let selected = models
            .iter_mut()
            .find(|model| model.model == "gpt-5.6-terra")
            .expect("Cloud model");
        selected.display_name = "Cloud Terra".into();
        selected.default_service_tier = Some("ultrafast".into());
        selected.service_tiers = vec![codex_protocol::openai_models::ModelServiceTier {
            id: "ultrafast".into(),
            name: "Ultrafast".into(),
            description: String::new(),
        }];
        let preset = selected.clone();
        assert!(app.chat_widget.on_models_loaded(request_id, Ok(models)));
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        while events.try_recv().is_ok() {}
        let original_status_line = app.chat_widget.status_line_text();
        let original_row = status_model_row(&mut app, &mut events);

        let event = AppEvent::ApplyModelSelection {
            model: "gpt-5.6-terra".into(),
            effort: Some(ReasoningEffortConfig::High),
        };
        // A write failure must leave the choice staged and keep TOML contents private.
        std::fs::write(&app.local_settings.user_config_path, "model = 'private")?;
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        let error = next_history_message(&mut events);
        insta::allow_duplicates! {
            insta::assert_snapshot!(error, @"■ Failed to save the default model. Could not reload your user config.");
        }
        assert!(!error.contains("private"));
        assert!(commands.try_recv().is_err());
        assert!(app.chat_widget.cloud_picker_selection.is_none());
        let staged_status_line = app.chat_widget.status_line_text().expect("status line");
        insta::allow_duplicates! {
            insta::assert_snapshot!(staged_status_line, @"Cloud Terra high");
        }
        assert_model_suggestion(&mut app, "Cloud Terra");
        let state = serde_json::to_value(app.chat_widget.statusline_state())?;
        let model = &state["thread"]["model"];
        assert_eq!(
            ["id", "display_name", "reasoning_level"].map(|field| model[field].as_str().unwrap()),
            ["gpt-5.6-terra", "Cloud Terra", "high"]
        );
        let messages = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        insta::allow_duplicates! {
            insta::assert_snapshot!(
                messages.join("\n"),
                @"• Model changed to gpt-5.6-terra high for this session only"
            );
        }
        assert_eq!(status_model_row(&mut app, &mut events), original_row);
        app.chat_widget.apply_external_edit("continue".into());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let op = next_user_turn_op(&mut ops);
        let admit = async {
            let command = commands.recv().await.expect("native admission request");
            let CloudOperation::SubmitUserMessage(params) = command.operation else {
                panic!("expected StartOrSteer");
            };
            assert_eq!(
                (params.model.as_deref(), params.effort, params.service_tier),
                (
                    Some("gpt-5.6-terra"),
                    Some(ReasoningEffortConfig::High),
                    None
                )
            );
            let response = receipt.map(|receipt| serde_json::to_value(receipt).unwrap());
            command.response.send(Ok(response)).unwrap();
        };
        let submit = Box::pin(super::super::user_turn_submission::try_submit_user_turn(
            &mut app,
            &mut server,
            thread_id,
            &op,
        ));
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(submit, admit)
        })
        .await?;
        assert!(result?);
        assert_eq!(
            (
                app.chat_widget.current_model(),
                app.chat_widget.current_reasoning_effort(),
                app.chat_widget.current_service_tier(),
            ),
            (
                original_model.as_str(),
                original_effort,
                original_tier.as_deref()
            ),
        );
        let input = app.chat_widget.capture_thread_input_state();
        let held = input.is_some_and(|input| input.has_unconfirmed_messages());
        assert_eq!(held, unconfirmed);
        let rejected = !admitted && !unconfirmed;
        let restored = if rejected { "continue" } else { "" };
        assert_eq!(app.chat_widget.composer_text_with_pending(), restored);
        assert_eq!(app.chat_widget.status_line_text(), Some(staged_status_line));
        let accepted = app.chat_widget.cloud_picker_selection.as_ref();
        assert_eq!(
            accepted.map(|selection| (selection.model.as_str(), selection.effort.clone())),
            admitted.then_some(("gpt-5.6-terra", Some(ReasoningEffortConfig::High))),
        );
        let model = status_model_row(&mut app, &mut events);
        if !admitted {
            assert_eq!(model, original_row);
        }
        if admitted {
            let status_line = app.chat_widget.status_line_text().expect("status line");
            insta::allow_duplicates! {
                insta::assert_snapshot!(format!("{status_line}\nModel: {model}"), @r"
                Cloud Terra high
                Model: Cloud Terra (reasoning high)
                ");
            }
            assert_model_suggestion(&mut app, "Cloud Terra");
            let command = if steered {
                "/model gpt-5.6-terra --reasoning=medium"
            } else {
                "/model --reasoning=medium"
            };
            app.chat_widget.apply_external_edit(command.into());
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            let mut messages = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let AppEvent::InsertHistoryCell(cell) = &event {
                    messages.push(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)));
                }
                Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            }
            assert!(commands.try_recv().is_err());
            insta::allow_duplicates! {
                insta::assert_snapshot!(
                    messages.join("\n"),
                    @"• Model changed to gpt-5.6-terra medium for this session only"
                );
            }
            let restaged = app.chat_widget.status_line_text();
            assert_eq!(restaged.as_deref(), Some("Cloud Terra medium"));
            assert_eq!(status_model_row(&mut app, &mut events), model);
            app.chat_widget.open_model_popup();
            let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
            let label = popup.lines().find(|line| line.contains("Accepted for"));
            assert!(popup.contains("Cloud Terra (current)"), "{popup}");
            app.chat_widget.open_reasoning_popup(preset);
            let efforts = render_bottom_popup(&app.chat_widget, /*width*/ 80);
            let current = efforts.lines().find(|row| row.contains("(current)"));
            assert!(current.unwrap().contains("Medium"), "{efforts}");
            insta::allow_duplicates! {
                insta::assert_snapshot!(label.unwrap().trim(), @"Accepted for future turns: gpt-5.6-terra · High");
                insta::assert_snapshot!(efforts.trim_end().lines().last().unwrap().trim(), @"enter session · esc back");
            }
            app.configure_test_thread(thread_id);
            assert!(app.chat_widget.cloud_picker_selection.is_none());
            assert_eq!(app.chat_widget.status_line_text(), restaged);
        } else if rejected {
            // Simulate preflight discarding the staged choice after a Cloud account change.
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            let Op::UserTurn {
                client_user_message_id,
                ..
            } = next_user_turn_op(&mut ops)
            else {
                unreachable!()
            };
            server.move_staged_cloud_settings(thread_id, ThreadId::new());
            app.chat_widget
                .restore_rejected_user_message(&client_user_message_id, "Account changed".into());
            assert_eq!(app.chat_widget.composer_text_with_pending(), "continue");
            let expected = app.chat_widget.model_display_name().to_owned();
            assert_model_suggestion(&mut app, &expected);
        }
        app.clear_active_thread().await;
        app.configure_test_thread(ThreadId::new());
        assert_eq!(app.chat_widget.status_line_text(), original_status_line);
    }
    Ok(())
}

#[tokio::test]
async fn model_default_saves_report_server_outcomes_and_target_server_profile() -> Result<()> {
    for outcome in ["saved", "overridden", "rejected"] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.config.model_reasoning_effort = Some(ReasoningEffortConfig::Medium);
        let local_config_path = app.config.codex_home.join("config.toml");
        let local_config_before = std::fs::read(&local_config_path).ok();
        let server_home = tempfile::tempdir()?;
        let base_path = server_home.path().join("config.toml");
        let profile_path = server_home.path().join("work.config.toml");
        let endpoint = "https://server.example.test/v1";
        let base = format!("openai_base_url = '{endpoint}'\n");
        std::fs::write(&base_path, &base)?;
        std::fs::write(&profile_path, "")?;
        let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
        loader_overrides.user_config_path =
            Some(AbsolutePathBuf::from_absolute_path(&profile_path)?);
        loader_overrides.user_config_profile = Some("work".parse()?);
        let overrides = if outcome == "overridden" {
            vec![
                (
                    "openai_base_url".into(),
                    toml::Value::String(endpoint.into()),
                ),
                (
                    "model_provider".into(),
                    toml::Value::String("openai".into()),
                ),
                ("model".into(), toml::Value::String("gpt-5.6-terra".into())),
                (
                    "model_reasoning_effort".into(),
                    toml::Value::String("low".into()),
                ),
                (
                    "plan_mode_reasoning_effort".into(),
                    toml::Value::String("low".into()),
                ),
                ("service_tier".into(), toml::Value::String("flex".into())),
            ]
        } else {
            Vec::new()
        };
        let config = ConfigBuilder::default()
            .codex_home(server_home.path().to_path_buf())
            .cli_overrides(overrides.clone())
            .loader_overrides(loader_overrides.clone())
            .harness_overrides(ConfigOverrides {
                cwd: Some(server_home.path().to_path_buf()),
                ..Default::default()
            })
            .build()
            .await?;
        let client = crate::start_embedded_app_server(
            codex_arg0::Arg0DispatchPaths::default(),
            config,
            overrides,
            loader_overrides,
            /*strict_config*/ false,
            codex_config::CloudConfigBundleLoader::default(),
            codex_feedback::CodexFeedback::new(),
            Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
            Default::default(),
            &mut codex_app_server_client::EmbeddedStorage::default(),
        )
        .await?;
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::InProcess(client),
            crate::app_server_session::ThreadParamsMode::Remote,
        );
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let defaults = crate::config_update::read_effective_config_with_optional_layers(
            &server.request_handle(),
            /*cwd*/ None,
            /*include_layers*/ false,
        )
        .await?;
        crate::app::new_session::overlay_model_providers(&mut app.config, &defaults.config);
        app.chat_widget = super::view_routing_tests::widget(&app, &mut tui);
        if outcome == "rejected" {
            std::fs::write(&profile_path, "[broken")?;
        }
        while events.try_recv().is_ok() {}
        for event in [
            AppEvent::PersistModelSelection {
                model: "gpt-5.5".into(),
                effort: Some(ReasoningEffortConfig::High),
            },
            AppEvent::PersistPlanModeReasoningEffort(Some(ReasoningEffortConfig::High)),
            AppEvent::PersistServiceTierSelection {
                service_tier: Some(ServiceTier::Fast.request_value().into()),
            },
            AppEvent::ApplyAdvancedReasoning {
                model: "gpt-5.5".into(),
                effort: ReasoningEffortConfig::Ultra,
            },
        ] {
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        }
        let mut service_tier_error = None;
        let messages = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    if outcome == "rejected" {
                        let text = lines_to_single_string(&cell.transcript_lines(/*width*/ 200));
                        if text.contains("Failed to save default service tier") {
                            service_tier_error = Some(
                                text.replace(&profile_path.display().to_string(), "<config-path>"),
                            );
                        }
                    }
                    Some(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            messages.matches("higher-priority").count(),
            if outcome == "overridden" { 4 } else { 0 }
        );
        assert_eq!(
            messages.matches("Failed to save").count(),
            if outcome == "rejected" { 4 } else { 0 }
        );
        if outcome == "overridden" {
            insta::assert_snapshot!("overridden_model_defaults", messages);
        }
        let persisted = std::fs::read_to_string(&profile_path)?;
        if outcome == "rejected" {
            insta::assert_snapshot!(
                "service_tier_default_save_error",
                service_tier_error.expect("expected a service-tier save error")
            );
            assert_eq!(persisted, "[broken");
            assert!(!messages.contains("Model changed"));
            assert!(!messages.contains("Service tier set"));
        } else {
            assert_eq!(
                toml::from_str::<toml::Value>(&persisted)?,
                toml::Value::Table(toml::toml! {
                    model = "gpt-5.5"
                    model_reasoning_effort = "medium"
                    plan_mode_reasoning_effort = "high"
                    service_tier = "fast"
                })
            );
        }
        assert_eq!(std::fs::read(&local_config_path).ok(), local_config_before);
        assert_eq!(std::fs::read_to_string(&base_path)?, base);
        if outcome != "rejected" {
            // A peer can switch providers or repoint the current one before Enter.
            for edit in [
                "model_provider = 'amazon-bedrock'",
                "openai_base_url = 'https://other.example.test/v1'",
            ] {
                let changed = format!("{edit}\n{persisted}");
                std::fs::write(&profile_path, &changed)?;
                app.apply_default_model_selection(
                    &mut server,
                    "gpt-5.6-terra".into(),
                    Some(ReasoningEffortConfig::High),
                )
                .await;
                assert_eq!(app.chat_widget.current_model(), "gpt-5.6-terra");
                assert_eq!(
                    app.config.model_reasoning_effort,
                    Some(ReasoningEffortConfig::Medium)
                );
                insta::allow_duplicates! {
                    insta::assert_snapshot!(
                        next_history_message(&mut events),
                        @"• Model changed to gpt-5.6-terra high for this session only"
                    );
                }
                let plan = Some(ReasoningEffortConfig::Medium);
                for event in [
                    AppEvent::UpdatePlanModeReasoningEffort(plan.clone()),
                    AppEvent::PersistPlanModeReasoningEffort(plan.clone()),
                ] {
                    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
                }
                assert_eq!(std::fs::read_to_string(&profile_path)?, changed);
                assert_eq!(
                    app.chat_widget.config_ref().plan_mode_reasoning_effort,
                    plan
                );
                assert_eq!(
                    app.config.plan_mode_reasoning_effort,
                    Some(ReasoningEffortConfig::High)
                );
                insta::allow_duplicates! {
                    insta::assert_snapshot!(next_history_message(&mut events), @"• Plan mode reasoning changed for this session only");
                }
            }
        }
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn changing_cloud_environment_carries_staged_settings_to_first_turn() -> Result<()> {
    use crate::app::backend_selection::NewBackendSession;
    use crate::app::backend_sessions::BackendSessions;
    use codex_app_server_protocol::ClientRequest;

    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let mut embedded = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let blank = embedded.start_thread(&app.config).await?;
    let source = blank.session.thread_id;
    let (client, mut commands, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 8);
    let owner = crate::backend_id::BackendId::new();
    let mut cloud = AppServerSession::new(
        owner,
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    app.app_server_target = crate::AppServerTarget::Cloud;
    app.bind_backend_workspace(&cloud, app.config.cwd.to_path_buf());
    app.threads
        .overview
        .blank_sessions
        .insert(source, blank.clone());
    app.enqueue_primary_thread_session(blank.session, blank.turns)
        .await?;
    app.chat_widget
        .apply_external_edit("keep this draft".into());
    let mut model = app.model_catalog.models()[0].clone();
    model.model = "model-selected-before-switch".into();
    cloud
        .stage_cloud_model_selection(source, &model, Some(ReasoningEffortConfig::High))
        .expect("stage model");
    cloud
        .toggle_cloud_service_tier(source, /*current*/ None, "fast".into())
        .expect("stage speed");

    // Use the embedded server for ordinary bootstrap requests. Observe the native admission
    // after the environment start to verify that pending choices moved to the new thread ID.
    let proxy = embedded.request_handle();
    let worker = tokio::spawn(async move {
        let mut starts = Vec::new();
        while let Some(command) = commands.recv().await {
            let request = match command.operation {
                CloudOperation::Request(request) => {
                    if matches!(&*request, ClientRequest::ThreadStart { .. }) {
                        starts.push(None);
                    }
                    *request
                }
                CloudOperation::StartThreadWithEnvironment {
                    request_id,
                    params,
                    environment: codex_app_server_client::EnvironmentSelection::Saved(id),
                } => {
                    starts.push(Some(id));
                    ClientRequest::ThreadStart {
                        request_id,
                        params: *params,
                    }
                }
                CloudOperation::SubmitUserMessage(params) => {
                    let turn = test_turn("first-turn", TurnStatus::InProgress, Vec::new());
                    let receipt =
                        serde_json::to_value(CloudUserMessageReceipt::Started(turn)).unwrap();
                    command.response.send(Ok(Ok(receipt))).unwrap();
                    return (starts, params);
                }
                _ => panic!("unexpected native operation before the first turn"),
            };
            let _ = command.response.send(proxy.request(request).await);
        }
        panic!("no native submission");
    });

    app.bind_test_backend(cloud.backend_id());
    let mut backends = BackendSessions::from_initial(cloud, vec![]);
    // Start Default without a project so the caller's Git checkout cannot affect routing.
    app.backend_preference_context.local_cwd = None;
    let default_switch = Box::pin(app.start_new_session_on_other_backend(
        &mut tui,
        &mut backends,
        owner,
        NewBackendSession::ChangeCloudEnvironment {
            source: owner.thread(source),
            environment: None,
        },
    ));
    tokio::time::timeout(std::time::Duration::from_secs(30), default_switch)
        .await?
        .expect("switch to Default");
    let default_draft = app.current_displayed_thread_id().expect("Default draft");
    let saved = codex_app_server_client::SavedEnvironment {
        id: "asenvcfg_saved".into(),
        name: "Saved".into(),
        workspace_shared: false,
    };
    let switch = Box::pin(app.start_new_session_on_other_backend(
        &mut tui,
        &mut backends,
        owner,
        NewBackendSession::ChangeCloudEnvironment {
            source: owner.thread(default_draft),
            environment: Some(saved),
        },
    ));
    tokio::time::timeout(std::time::Duration::from_secs(30), switch)
        .await?
        .expect("switch environment");
    let destination = app.chat_widget.thread_id().expect("new Cloud draft");
    let footer = app.chat_widget.status_line_text().expect("draft footer");
    assert!(
        footer.contains("model-selected-before-switch high"),
        "{footer}"
    );
    assert_ne!(source, destination);
    assert!(!app.threads.overview.removed_threads.contains(&source));
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let op = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::CodexOp(op @ Op::UserTurn { .. })
            | AppEvent::SubmitThreadOp {
                op: op @ Op::UserTurn { .. },
                ..
            } => Some(op),
            _ => None,
        })
        .unwrap_or_else(|| next_user_turn_op(&mut ops));
    let slot = backends.registered_slot(app.selected_backend_id());
    let submit = Box::pin(super::super::user_turn_submission::try_submit_user_turn(
        &mut app,
        backends.session_at_mut(slot),
        destination,
        &op,
    ));
    assert!(tokio::time::timeout(std::time::Duration::from_secs(5), submit).await??);
    let (starts, params) =
        tokio::time::timeout(std::time::Duration::from_secs(5), worker).await??;
    assert_eq!(starts, vec![None, Some("asenvcfg_saved".to_string())]);
    assert_eq!(
        (
            params.thread_id,
            params.model,
            params.effort,
            params.service_tier
        ),
        (
            destination.to_string(),
            Some(model.model),
            Some(ReasoningEffortConfig::High),
            Some(Some("fast".into()))
        )
    );
    embedded.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cloud_environment_preference_falls_back_when_catalog_is_unavailable() -> Result<()> {
    use crate::app::backend_selection::NewBackendSession;
    use crate::app::backend_sessions::BackendSessions;
    use codex_app_server_client::EnvironmentSelection;
    use codex_app_server_protocol::ClientRequest;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let mut local = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let local_owner = local.backend_id();
    let local_settings = app.backend_settings();
    let blank = local.start_thread(&app.config).await?;
    let proxy = local.request_handle();

    let (client, mut commands, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 8);
    let cloud_owner = crate::backend_id::BackendId::new();
    let cloud = AppServerSession::new(
        cloud_owner,
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    app.app_server_target = crate::AppServerTarget::Cloud;
    app.bind_backend_workspace(&cloud, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(blank.session, blank.turns)
        .await?;
    app.chat_widget.apply_external_edit("carry me".into());

    app.bind_test_backend(cloud.backend_id());
    let mut backends = BackendSessions::from_initial(cloud, vec![local]);
    backends.settings.insert(local_owner, local_settings);
    let saved = codex_app_server_client::SavedEnvironment {
        id: "asenvcfg_rust".into(),
        name: "Rust".into(),
        workspace_shared: false,
    };
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let worker = tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            let request = match command.operation {
                CloudOperation::Request(request) => {
                    if matches!(&*request, ClientRequest::ThreadStart { .. }) {
                        started_tx.send(None).unwrap();
                    }
                    *request
                }
                CloudOperation::StartThreadWithEnvironment {
                    request_id,
                    environment: EnvironmentSelection::Saved(id),
                    params,
                } => {
                    started_tx.send(Some(id)).unwrap();
                    ClientRequest::ThreadStart {
                        request_id,
                        params: *params,
                    }
                }
                CloudOperation::Shutdown => {
                    command
                        .response
                        .send(Ok(Ok(serde_json::Value::Null)))
                        .unwrap();
                    return;
                }
                CloudOperation::UnsubscribeIfIdle { .. } => {
                    command
                        .response
                        .send(Ok(Ok(serde_json::Value::Null)))
                        .unwrap();
                    continue;
                }
                _ => panic!("unexpected Cloud operation for this draft"),
            };
            let _ = command.response.send(proxy.request(request).await);
        }
    });
    for (owner, selection) in [
        (
            cloud_owner,
            NewBackendSession::ChangeCloudEnvironment {
                source: cloud_owner.thread(app.current_displayed_thread_id().expect("Cloud draft")),
                environment: Some(saved.clone()),
            },
        ),
        (local_owner, NewBackendSession::CarryDraft),
        (cloud_owner, NewBackendSession::CarryDraft),
    ] {
        Box::pin(app.start_new_session_on_other_backend(&mut tui, &mut backends, owner, selection))
            .await
            .expect("carry draft");
        assert_eq!(app.chat_widget.composer_text_with_pending(), "carry me");
        if owner == cloud_owner {
            assert_eq!(started_rx.try_recv()?, Some(saved.id.clone()));
        } else {
            let mode = crate::bottom_pane::RestrictedInputMode::CloudHandoff;
            app.chat_widget
                .handle_restricted_key(KeyCode::Enter.into(), mode);
        }
    }
    assert_eq!(app.chat_widget.view_id().backend_id, Some(cloud_owner));
    for _ in 0..2 {
        app.chat_widget
            .restore_startup_input_when_ready(&mut None, &mut false);
    }
    let submissions = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| matches!(event, AppEvent::CodexOp(Op::UserTurn { .. })))
        .count();
    assert_eq!(submissions, 1);
    let persisted: toml::Value = toml::from_str(&std::fs::read_to_string(
        &app.local_settings.user_config_path,
    )?)?;
    let defaults = app.local_settings.tui.default_cloud_environments.clone();
    assert!(!defaults.is_empty());
    let saved_defaults: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, String>,
    > = persisted["tui"]["default_cloud_environments"]
        .clone()
        .try_into()?;
    assert_eq!(saved_defaults, defaults);
    let reloaded = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(app.local_settings.codex_home.to_path_buf())
        .fallback_cwd(Some(app.launch_cwd.clone()))
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    app.local_settings = app.local_settings.reloaded(&reloaded.config_layer_stack)?;
    assert_eq!(app.local_settings.tui.default_cloud_environments, defaults);
    let original_project = app.backend_preference_context.local_cwd.clone();
    let other_project = tempfile::tempdir()?;
    app.backend_preference_context.local_cwd = Some(other_project.path().to_path_buf());
    let cloud_slot = backends.registered_slot(app.selected_backend_id());
    assert_eq!(
        app.preferred_cloud_environment(&app.local_settings, backends.session_at_mut(cloud_slot))
            .await,
        None
    );
    app.backend_preference_context.local_cwd = original_project;
    for event in [
        AppEvent::NewSession { name: None },
        AppEvent::NewAgentsOverviewSession {
            backend_id: Some(cloud_owner),
            cwd: None,
        },
    ] {
        Box::pin(app.handle_event(&mut tui, backends.session_at_mut(cloud_slot), event)).await?;
        // This fixture has no native catalog, so the saved ID must not be reused.
        assert_eq!(started_rx.try_recv()?, None);
        let thread_id = app.current_displayed_thread_id().expect("new Cloud draft");
        assert!(
            !app.threads
                .overview
                .draft_cloud_environments
                .contains_key(&thread_id)
        );
    }

    app.backend_preference_context.cli_cloud_environment = Some("asenvcfg_cli".into());
    Box::pin(app.handle_event(
        &mut tui,
        backends.session_at_mut(cloud_slot),
        AppEvent::NewAgentsOverviewSession {
            backend_id: Some(cloud_owner),
            cwd: None,
        },
    ))
    .await?;
    assert_eq!(started_rx.try_recv()?, Some("asenvcfg_cli".into()));
    let draft = app.current_displayed_thread_id().expect("CLI Cloud draft");
    assert_eq!(
        app.threads.overview.draft_cloud_environments[&draft].1.name,
        "asenvcfg_cli"
    );
    app.backend_preference_context.cli_cloud_environment = None;

    for (owner, reset_environment) in [
        (local_owner, false),
        (cloud_owner, false),
        (cloud_owner, true),
        (cloud_owner, false),
    ] {
        let selection = if reset_environment {
            NewBackendSession::ChangeCloudEnvironment {
                source: owner.thread(app.current_displayed_thread_id().expect("Cloud draft")),
                environment: None,
            }
        } else {
            NewBackendSession::Fresh { name: None }
        };
        Box::pin(app.start_new_session_on_other_backend(&mut tui, &mut backends, owner, selection))
            .await
            .expect("start conversation");
        if owner == cloud_owner {
            assert_eq!(started_rx.try_recv()?, None);
        }
    }

    let cloud_slot = backends.registered_slot(app.selected_backend_id());
    Box::pin(app.handle_event(
        &mut tui,
        backends.session_at_mut(cloud_slot),
        AppEvent::NewAgentsOverviewSession {
            backend_id: Some(cloud_owner),
            cwd: None,
        },
    ))
    .await?;
    assert_eq!(started_rx.try_recv()?, None);
    let thread_id = app
        .current_displayed_thread_id()
        .expect("new Default draft");
    assert!(
        !app.threads
            .overview
            .draft_cloud_environments
            .contains_key(&thread_id)
    );

    assert!(
        app.local_settings
            .tui
            .default_cloud_environments
            .values()
            .all(std::collections::BTreeMap::is_empty)
    );
    let persisted: toml::Value = toml::from_str(&std::fs::read_to_string(
        &app.local_settings.user_config_path,
    )?)?;
    assert!(
        persisted
            .get("tui")
            .and_then(|tui| tui.get("default_cloud_environments"))
            .and_then(toml::Value::as_table)
            .is_none_or(|projects| projects
                .values()
                .all(|users| users.as_table().is_some_and(toml::map::Map::is_empty)))
    );
    // Another TUI updates the shared user config while this instance still has Default cached.
    let (project, user) = app
        .backend_preference_context
        .scope()
        .await
        .expect("project scope");
    ConfigEditsBuilder::for_config_path(app.local_settings.user_config_path.as_path())
        .with_edits([crate::legacy_core::config::edit::ConfigEdit::SetPath {
            segments: vec![
                "tui".into(),
                "default_cloud_environments".into(),
                project,
                user,
            ],
            value: toml_edit::value(saved.id.clone()),
        }])
        .apply()
        .await
        .expect("external config edit");
    assert!(
        app.local_settings
            .tui
            .default_cloud_environments
            .values()
            .all(std::collections::BTreeMap::is_empty)
    );
    app.backend_preference_context.test_cloud_environments = Some(vec![saved.clone()]);
    Box::pin(app.handle_event(
        &mut tui,
        backends.session_at_mut(cloud_slot),
        AppEvent::NewSession { name: None },
    ))
    .await?;
    assert_eq!(started_rx.try_recv()?, Some(saved.id.clone()));
    let thread_id = app
        .current_displayed_thread_id()
        .expect("first new Cloud draft");
    assert_eq!(
        app.threads
            .overview
            .draft_cloud_environments
            .get(&thread_id),
        Some(&(cloud_owner, saved))
    );

    backends.shutdown().await?;
    worker.await?;
    Ok(())
}
