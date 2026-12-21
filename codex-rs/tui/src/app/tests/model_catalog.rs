use super::*;
use crate::status::StatusAccountDisplay;
use assert_matches::assert_matches;
use codex_config::types::ModelAvailabilityNuxConfig;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::openai_models::ModelAvailabilityNux;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc::unbounded_channel;

fn all_model_presets() -> Vec<ModelPreset> {
    crate::test_support::TEST_MODEL_PRESETS.clone()
}

fn bedrock_model_presets() -> Vec<ModelPreset> {
    create_model_provider(
        ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
        /*auth_manager*/ None,
    )
    .models_manager_without_cache(/*config_model_catalog*/ None)
    .try_list_models()
    .expect("Bedrock model catalog")
}

#[tokio::test]
async fn queued_model_choice_expires_when_the_default_provider_changes() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let (mut server, requests, proxy) =
        Box::pin(session_lifecycle_requests::start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        ))
        .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let original = app.chat_widget.current_model().to_string();
    while events.try_recv().is_ok() {}
    // An old row may arrive after a local switch, or after a different chat became active.
    for (origin, switched) in [(thread_id, true), (ThreadId::new(), false)] {
        let provider_revision = app.model_catalog.provider_revision();
        if switched {
            app.model_catalog.select_default_for_test("alternate");
        }
        let queued = AppEvent::ScopedModelPicker {
            backend: server.backend_id(),
            provider_revision,
            thread_id: Some(origin),
            event: Box::new(AppEvent::SelectSessionModel {
                model: "foreign-only".into(),
                effort: None,
                service_tier: None,
            }),
        };
        Box::pin(app.handle_event(&mut tui, &mut server, queued)).await?;
        assert_eq!(app.chat_widget.current_model(), original);
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, AppEvent::InsertHistoryCell(_)))
        );
    }
    assert!(
        session_lifecycle_requests::recorded_params(&requests, "thread/settings/update").is_empty()
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn model_picker_refresh_updates_app_catalog_from_app_server() -> Result<()> {
    let (mut app, mut rx, _op_rx) = make_test_app_with_channels().await;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    app_server.catalogs = app.chat_widget.model_catalog().catalogs.clone();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let fast = Some(ServiceTier::Fast.request_value());
    let thread_id = ThreadId::new();
    let mut session = test_thread_session(thread_id, test_path_buf("/tmp/project"));
    session.model = "gpt-5.5".to_string();
    app.bind_task_root(thread_id);
    app.bind_thread_view(Some(thread_id));
    app.threads.thread_event_channels.insert(
        thread_id,
        ThreadEventChannel::new_with_session(/*capacity*/ 4, session.clone(), Vec::new()),
    );
    app.chat_widget.handle_thread_session(session.clone());
    app.chat_widget
        .set_feature_enabled(Feature::FastMode, /*enabled*/ true);
    app.chat_widget.open_model_popup();
    let request_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .expect("initial model request");
    let mut hidden = all_model_presets();
    for preset in &mut hidden {
        preset.show_in_picker = false;
    }
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::ModelsLoaded {
            request_id,
            result: Ok(hidden),
        },
    ))
    .await?;
    app.chat_widget.open_model_popup();
    assert!(app.chat_widget.no_modal_or_popup_active());
    let request = std::iter::from_fn(|| rx.try_recv().ok())
        .find(|event| matches!(event, AppEvent::FetchModels { .. }))
        .expect("catalog request");

    Box::pin(app.handle_event(&mut tui, &mut app_server, request)).await?;
    let mut loaded = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            if let Some(event @ AppEvent::ModelsLoaded { .. }) = rx.recv().await {
                break event;
            }
        }
    })
    .await?;
    let AppEvent::ModelsLoaded {
        result: Ok(models), ..
    } = &mut loaded
    else {
        panic!("model/list should return models");
    };
    assert!(!models.is_empty());
    for model in models.iter_mut() {
        model.is_default = model.model == "gpt-5.5";
        model.default_service_tier = model
            .is_default
            .then(|| ServiceTier::Fast.request_value().to_string());
        model.available_access_programs =
            Some(codex_protocol::openai_models::ModelAccessPrograms {
                daybreak_availability: Default::default(),
                has_unknown_cyber_programs: false,
                cyber: vec![codex_protocol::turn_input::CyberAccessProgram::Standard],
            });
    }
    let expected = models.clone();
    Box::pin(app.handle_event(&mut tui, &mut app_server, loaded)).await?;
    assert!(app.chat_widget.no_modal_or_popup_active());
    app.chat_widget.open_model_popup();
    assert!(!app.chat_widget.no_modal_or_popup_active());

    session.service_tier = fast.map(str::to_string);
    let channel = &app.threads.thread_event_channels[&thread_id];
    let cached = channel.store.lock().await.session.clone();
    assert_eq!(cached.as_ref(), Some(&session));
    app.chat_widget.handle_thread_session(test_thread_session(
        ThreadId::new(),
        test_path_buf("/tmp/other"),
    ));
    app.chat_widget.handle_thread_session(cached.unwrap());
    assert_eq!(app.chat_widget.current_service_tier(), fast);
    let stale = AppEvent::ModelsLoaded {
        request_id: uuid::Uuid::new_v4(),
        result: Ok(all_model_presets()),
    };
    Box::pin(app.handle_event(&mut tui, &mut app_server, stale)).await?;
    assert_eq!(
        (
            app.model_catalog.try_list_models().unwrap(),
            app.chat_widget.model_catalog().try_list_models().unwrap(),
        ),
        (expected.clone(), expected)
    );
    app.chat_widget.update_account_state(
        Some(StatusAccountDisplay::ApiKey),
        /*plan_type*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
    );
    let request_id = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .last()
        .expect("account-scoped model refresh");
    let stripped = app.chat_widget.model_catalog().try_list_models()?;
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::ApiKeyCompatModelsLoaded {
            request_id,
            result: Ok(stripped.clone()),
        },
    ))
    .await?;
    assert_eq!(app.model_catalog.try_list_models()?, stripped);

    // Refreshing a resumed provider changes the picker, but not the defaults used below.
    let mut other = test_thread_session(ThreadId::new(), test_path_buf("/tmp/other"));
    other.model_provider_id = "alternate".into();
    app.chat_widget.handle_thread_session(other);
    let request_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .expect("provider-scoped model refresh");
    let mut alternate = stripped[0].clone();
    alternate.model = "alternate-only".into();
    alternate.default_service_tier = None;
    alternate.show_in_picker = true;
    alternate.supported_reasoning_efforts.push(
        codex_protocol::openai_models::ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Persistent,
            description: "Continue working".into(),
        },
    );
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::ApiKeyCompatModelsLoaded {
            request_id,
            result: Ok(vec![alternate.clone()]),
        },
    ))
    .await?;
    assert_eq!(app.model_catalog.models(), vec![alternate]);

    Arc::make_mut(&mut app.model_catalog).backend = Some(app_server.backend_id());
    let cfg = serde_json::from_value(serde_json::json!({"config":{"model_provider":"alternate"}}))?;
    let mut destination = app.config.clone();
    let prefs = &app.local_settings;
    let choices = app
        .new_session_execution(&mut destination, &app_server, prefs, Some(&cfg))
        .await?;
    assert!(choices.persistent_available);

    // Neither a different file catalog nor an unscoped picker can establish
    // that the destination provider supports Persistent.
    let mut changed = destination.clone();
    changed.model_catalog = Some(Default::default());
    assert!(!app_server.persistent_available_for_new_chat(
        &changed,
        "alternate",
        changed.model.as_deref(),
    ));
    let mut unscoped = app_server.request_view();
    unscoped.catalogs = crate::model_catalog::ProviderCatalogs::new(
        /*provider*/ None,
        app.model_catalog.models().to_vec(),
        /*definition*/ None,
    );
    assert!(!unscoped.persistent_available_for_new_chat(
        &destination,
        "alternate",
        destination.model.as_deref(),
    ));

    let mut config = app.config.clone();
    config.service_tier = None;
    config.features.enable(Feature::FastMode)?;
    for (model, expected_tier) in [(None, fast), (Some("gpt-5.6-terra"), Some("default"))] {
        config.model = model.map(str::to_string);
        let started = app_server.start_thread(&config).await?;
        assert_eq!(started.session.service_tier.as_deref(), expected_tier);
    }
    app_server.shutdown().await?;
    Ok(())
}

fn model_presets_with_test_upgrades() -> Vec<ModelPreset> {
    let mut presets = all_model_presets();
    let mut preset = presets
        .iter()
        .find(|preset| preset.model == "gpt-5.5")
        .expect("current model template")
        .clone();
    // Catalog-provided migration metadata is independent of the retired model's prompts.
    preset.id = "gpt-5.2".to_string();
    preset.model = "gpt-5.2".to_string();
    preset.upgrade = Some(ModelUpgrade {
        id: "gpt-5.5".to_string(),
        migration_config_key: "hide_test_migration_prompt".to_string(),
        model_link: None,
        upgrade_copy: None,
        migration_markdown: None,
        retirement_at: None,
    });
    presets.push(preset);
    presets
}

fn model_availability_nux_config(shown_count: &[(&str, u32)]) -> ModelAvailabilityNuxConfig {
    ModelAvailabilityNuxConfig {
        shown_count: shown_count
            .iter()
            .map(|(model, count)| ((*model).to_string(), *count))
            .collect(),
    }
}

fn model_migration_copy_to_plain_text(copy: &crate::model_migration::ModelMigrationCopy) -> String {
    if let Some(markdown) = copy.markdown.as_ref() {
        return markdown.clone();
    }
    let mut s = String::new();
    for span in &copy.heading {
        s.push_str(&span.content);
    }
    s.push('\n');
    s.push('\n');
    for line in &copy.content {
        for span in &line.spans {
            s.push_str(&span.content);
        }
        s.push('\n');
    }
    s
}

#[tokio::test]
async fn model_migration_prompt_only_shows_for_deprecated_models() {
    let seen = BTreeMap::new();
    let presets = model_presets_with_test_upgrades();
    assert!(should_show_model_migration_prompt(
        "openai", "gpt-5.2", "gpt-5.5", &seen, &presets
    ));
    assert!(should_show_model_migration_prompt(
        "openai",
        "gpt-5.4",
        "gpt-6-sol",
        &seen,
        &presets
    ));
    assert!(!should_show_model_migration_prompt(
        "openai", "gpt-5.4", "gpt-5.4", &seen, &presets
    ));
}

#[test]
fn retired_model_migration_respects_catalog_metadata() {
    for model in ["gpt-5.4-mini", "gpt-5.4", "openai.gpt-5.4"] {
        let mut presets = model_presets_with_test_upgrades();
        let current = presets
            .iter_mut()
            .find(|preset| preset.model == "gpt-5.2")
            .expect("test preset");
        current.id = model.to_string();
        current.model = model.to_string();
        let expected = current.upgrade.clone();
        assert_eq!(
            model_upgrade_for_migration("openai", model, &presets),
            expected
        );

        presets
            .iter_mut()
            .find(|preset| preset.model == model)
            .expect("catalog preset")
            .upgrade = None;
        assert_eq!(model_upgrade_for_migration("openai", model, &presets), None);
    }
}

#[test]
fn select_model_availability_nux_picks_only_eligible_model() {
    let mut presets = all_model_presets();
    presets.iter_mut().for_each(|preset| {
        preset.availability_nux = None;
    });
    let target = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.6-terra")
        .expect("target preset present");
    target.availability_nux = Some(ModelAvailabilityNux {
        message: "gpt-5.6-terra is available".to_string(),
    });

    let selected = select_model_availability_nux(&presets, &model_availability_nux_config(&[]));

    assert_eq!(
        selected,
        Some(StartupTooltipOverride {
            model_slug: "gpt-5.6-terra".to_string(),
            message: "gpt-5.6-terra is available".to_string(),
        })
    );
}

#[test]
fn select_model_availability_nux_does_not_fall_back_to_older_announcement() {
    let mut presets = all_model_presets();
    presets.iter_mut().for_each(|preset| {
        preset.availability_nux = None;
    });
    let gpt_5 = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.6-terra")
        .expect("gpt-5.6-terra preset present");
    gpt_5.availability_nux = Some(ModelAvailabilityNux {
        message: "gpt-5.6-terra is available".to_string(),
    });
    let gpt_5_2 = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.5")
        .expect("gpt-5.5 preset present");
    gpt_5_2.availability_nux = Some(ModelAvailabilityNux {
        message: "gpt-5.5 is available".to_string(),
    });

    let selected = select_model_availability_nux(
        &presets,
        &model_availability_nux_config(&[("gpt-5.6-terra", MODEL_AVAILABILITY_NUX_MAX_SHOW_COUNT)]),
    );

    assert_eq!(selected, None);
}

#[test]
fn select_model_availability_nux_uses_existing_model_order_as_priority() {
    let mut presets = all_model_presets();
    presets.iter_mut().for_each(|preset| {
        preset.availability_nux = None;
    });
    let first = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.5")
        .expect("gpt-5.5 preset present");
    first.availability_nux = Some(ModelAvailabilityNux {
        message: "first".to_string(),
    });
    let second = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.6-terra")
        .expect("gpt-5.6-terra preset present");
    second.availability_nux = Some(ModelAvailabilityNux {
        message: "second".to_string(),
    });

    let selected = select_model_availability_nux(&presets, &model_availability_nux_config(&[]));

    assert_eq!(
        selected,
        Some(StartupTooltipOverride {
            model_slug: "gpt-5.6-terra".to_string(),
            message: "second".to_string(),
        })
    );
}

#[test]
fn select_model_availability_nux_returns_none_when_all_models_are_exhausted() {
    let mut presets = all_model_presets();
    presets.iter_mut().for_each(|preset| {
        preset.availability_nux = None;
    });
    let target = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.6-terra")
        .expect("target preset present");
    target.availability_nux = Some(ModelAvailabilityNux {
        message: "gpt-5.6-terra is available".to_string(),
    });

    let selected = select_model_availability_nux(
        &presets,
        &model_availability_nux_config(&[("gpt-5.6-terra", MODEL_AVAILABILITY_NUX_MAX_SHOW_COUNT)]),
    );

    assert_eq!(selected, None);
}

#[tokio::test]
async fn prepare_startup_tooltip_override_persists_model_availability_nux_count() {
    let codex_home = tempdir().expect("temp codex home");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("config");
    let mut presets = all_model_presets();
    presets.iter_mut().for_each(|preset| {
        preset.availability_nux = None;
    });
    let target = presets
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.6-terra")
        .expect("target preset present");
    target.availability_nux = Some(ModelAvailabilityNux {
        message: "gpt-5.6-terra is available".to_string(),
    });

    let mut local_settings = crate::test_support::client_settings(&config);
    let stored = std::fs::read(&local_settings.user_config_path).ok();
    let hidden = prepare_startup_tooltip_override(
        &mut local_settings,
        &presets,
        /*is_first_run*/ false,
        /*owned_screen*/ true,
        /*selected*/ None,
    )
    .await;
    let counts = &local_settings.tui.model_availability_nux.shown_count;
    assert!(counts.is_empty());
    assert_eq!(std::fs::read(&local_settings.user_config_path).ok(), stored);
    let tooltip = prepare_startup_tooltip_override(
        &mut local_settings,
        &presets,
        /*is_first_run*/ false,
        /*owned_screen*/ false,
        /*selected*/ None,
    )
    .await;
    assert_eq!(hidden, tooltip);

    assert_eq!(tooltip.as_deref(), Some("gpt-5.6-terra is available"));
    assert_eq!(
        local_settings.tui.model_availability_nux.shown_count,
        HashMap::from([("gpt-5.6-terra".to_string(), 1)])
    );

    let reloaded = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("reloaded config");
    assert_eq!(
        reloaded.model_availability_nux.shown_count,
        HashMap::from([("gpt-5.6-terra".to_string(), 1)])
    );
}

#[tokio::test]
async fn accepted_model_migration_persists_target_default_reasoning_effort() -> Result<()> {
    let mut migration_copies = Vec::new();
    for (model, replacement, provider_id, presets) in [
        ("gpt-5.4", "gpt-6-sol", "openai", all_model_presets()),
        ("gpt-5.4-mini", "gpt-6-luna", "openai", all_model_presets()),
        ("gpt-5.5", "gpt-6-sol", "openai", all_model_presets()),
        ("gpt-5.6-luna", "gpt-6-luna", "openai", all_model_presets()),
        ("gpt-5.6-terra", "gpt-6-sol", "openai", all_model_presets()),
        ("gpt-5.6-sol", "gpt-6-sol", "openai", all_model_presets()),
        (
            "openai.gpt-5.4",
            "openai.gpt-6-sol",
            "amazon-bedrock",
            bedrock_model_presets(),
        ),
    ] {
        let codex_home = tempdir()?;
        std::fs::write(
            codex_home.path().join("config.toml"),
            format!(
                "model = \"{model}\"\nmodel_reasoning_effort = \"xhigh\"\nmodel_provider = \"{provider_id}\"\n"
            ),
        )?;
        let mut config = ConfigBuilder::default()
            .codex_home(codex_home.path().to_path_buf())
            .build()
            .await?;
        let current_model = config.model.clone().expect("saved model");
        let provider = config.model_provider.clone();
        let upgrade = model_upgrade_for_migration(provider_id, &current_model, &presets)
            .expect("catalog selection should have an upgrade");
        assert_eq!(upgrade.id, replacement);
        assert!(should_show_model_migration_prompt(
            provider_id,
            &current_model,
            &upgrade.id,
            &BTreeMap::new(),
            &presets,
        ));
        let target =
            target_preset_for_upgrade(&presets, &upgrade.id).expect("available replacement");
        let target_effort = target.default_reasoning_effort.clone();
        let can_opt_out = presets.iter().any(|preset| preset.model == current_model);
        let copy = migration_copy_for_models(
            &current_model,
            &upgrade.id,
            upgrade.model_link,
            upgrade.upgrade_copy,
            upgrade.migration_markdown,
            target.display_name.clone(),
            Some(target.description.clone()),
            can_opt_out,
        );
        migration_copies.push(model_migration_copy_to_plain_text(&copy));

        let (tx_raw, mut rx) = unbounded_channel();
        let app_event_tx = AppEventSender::new(tx_raw);
        apply_accepted_model_migration(
            &mut config,
            &mut crate::app_server_session::StartupLaunchChoices::default(),
            &app_event_tx,
            current_model,
            upgrade.id,
            target_effort.clone(),
        );

        assert_eq!(
            (
                config.model.as_deref(),
                config.model_reasoning_effort.as_ref(),
                config.model_provider_id.as_str(),
                &config.model_provider,
            ),
            (
                Some(replacement),
                Some(&target_effort),
                provider_id,
                &provider
            )
        );

        let acknowledged = rx.try_recv().expect("acknowledged event");
        assert_matches!(
            acknowledged,
            AppEvent::PersistModelMigrationPromptAcknowledged { from_model, to_model }
                if from_model == model && to_model == replacement
        );

        let update_model = rx.try_recv().expect("update model event");
        assert_matches!(
            update_model,
            AppEvent::UpdateModel(updated_model) if updated_model == replacement
        );

        let update_effort = rx.try_recv().expect("update effort event");
        assert_matches!(
            update_effort,
            AppEvent::UpdateReasoningEffort(Some(effort)) if effort == target_effort
        );

        let persist_selection = rx.try_recv().expect("persist model selection event");
        assert_matches!(
            persist_selection,
            AppEvent::PersistModelSelection { model: selected_model, effort }
                if selected_model == replacement && effort == Some(target_effort)
        );
    }
    assert_snapshot!(migration_copies.join("\n"), @r"
    GPT-5.4 is no longer available

    Codex now uses GPT-6 Sol in place of GPT-5.4. Switch to GPT-6 Sol to continue.

    GPT-5.4 Mini is no longer available

    Codex now uses GPT-6 Luna in place of GPT-5.4 Mini. Switch to GPT-6 Luna to continue.

    Meet GPT-6 Sol

    Our latest Sol is more intelligent and more efficient so your usage limits go further. This model is a great daily driver for complex tasks, especially coding.

    Meet GPT-6 Luna

    Our latest Luna is significantly more efficient, so your usage limits go even further. Reach for it for any job that doesn't require frontier intelligence.

    Meet GPT-6 Sol

    Our latest Sol is more intelligent and more efficient so your usage limits go further. This model is a great daily driver for complex tasks, especially coding.

    Meet GPT-6 Sol

    Our latest Sol is more intelligent and more efficient so your usage limits go further. This model is a great daily driver for complex tasks, especially coding.

    GPT-5.4 on Amazon Bedrock is no longer offered in Codex

    Codex now uses GPT-6 Sol on Amazon Bedrock in place of GPT-5.4 on Amazon Bedrock. Switch to GPT-6 Sol on Amazon Bedrock to continue.
    ");
    Ok(())
}

#[tokio::test]
async fn model_migration_prompt_respects_hide_flag_and_self_target() {
    for (model, previous_target, target, presets) in [
        (
            "gpt-5.4-mini",
            "gpt-5.6-luna",
            "gpt-6-luna",
            all_model_presets(),
        ),
        ("gpt-5.4", "gpt-5.6-terra", "gpt-6-sol", all_model_presets()),
        (
            "openai.gpt-5.4",
            "openai.gpt-5.6-terra",
            "openai.gpt-6-sol",
            bedrock_model_presets(),
        ),
    ] {
        let provider_id = if model == "openai.gpt-5.4" {
            "amazon-bedrock"
        } else {
            "openai"
        };
        // A previously acknowledged intermediate upgrade must not hide the new target.
        let mut seen = BTreeMap::from([(model.to_string(), previous_target.to_string())]);
        assert!(should_show_model_migration_prompt(
            provider_id,
            model,
            target,
            &seen,
            &presets
        ));
        seen.insert(model.to_string(), target.to_string());
        assert!(!should_show_model_migration_prompt(
            provider_id,
            model,
            target,
            &seen,
            &presets
        ));
        assert!(!should_show_model_migration_prompt(
            provider_id,
            target,
            target,
            &seen,
            &presets
        ));
    }
}

#[tokio::test]
async fn model_migration_prompt_skips_when_target_missing_or_hidden() {
    for (model, target_model, mut available) in [
        ("gpt-5.4-mini", "gpt-6-luna", all_model_presets()),
        ("gpt-5.4", "gpt-6-sol", all_model_presets()),
        (
            "openai.gpt-5.4",
            "openai.gpt-6-sol",
            bedrock_model_presets(),
        ),
    ] {
        let provider_id = if model == "openai.gpt-5.4" {
            "amazon-bedrock"
        } else {
            "openai"
        };
        let target = available
            .iter_mut()
            .find(|preset| preset.model == target_model)
            .expect("target preset present");
        target.show_in_picker = false;
        assert!(!should_show_model_migration_prompt(
            provider_id,
            model,
            target_model,
            &BTreeMap::new(),
            &available,
        ));
        assert!(target_preset_for_upgrade(&available, target_model).is_none());

        available.retain(|preset| preset.model != target_model);
        assert!(!should_show_model_migration_prompt(
            provider_id,
            model,
            target_model,
            &BTreeMap::new(),
            &available,
        ));
        assert!(target_preset_for_upgrade(&available, target_model).is_none());
    }
}

#[tokio::test]
async fn model_migration_prompt_shows_for_hidden_model() {
    let codex_home = tempdir().expect("temp codex home");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("config");

    let mut available_models = model_presets_with_test_upgrades();
    let current = available_models
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.2")
        .expect("gpt-5.2 preset present");
    current.show_in_picker = false;
    let current = current.clone();
    assert!(
        !current.show_in_picker,
        "expected gpt-5.2 to be hidden from picker for this test"
    );

    let upgrade = current.upgrade.as_ref().expect("upgrade configured");
    available_models
        .iter_mut()
        .find(|preset| preset.model == upgrade.id)
        .expect("upgrade target present")
        .show_in_picker = true;
    assert!(
        should_show_model_migration_prompt(
            "openai",
            &current.model,
            &upgrade.id,
            &config.notices.model_migrations,
            &available_models,
        ),
        "expected migration prompt to be eligible for hidden model"
    );

    let target =
        target_preset_for_upgrade(&available_models, &upgrade.id).expect("upgrade target present");
    let target_description = (!target.description.is_empty()).then(|| target.description.clone());
    let can_opt_out = true;
    let copy = migration_copy_for_models(
        &current.model,
        &upgrade.id,
        upgrade.model_link.clone(),
        upgrade.upgrade_copy.clone(),
        upgrade.migration_markdown.clone(),
        target.display_name.clone(),
        target_description,
        can_opt_out,
    );

    assert_snapshot!(
        "model_migration_prompt_shows_for_hidden_model",
        model_migration_copy_to_plain_text(&copy)
    );
}

fn set_cached_chatgpt_model(app: &mut App) {
    use codex_app_server_protocol::AuthMode;
    use codex_protocol::account::PlanType;

    app.chat_widget.update_account_state(
        crate::app_server_session::status_account_display_from_auth_mode(
            Some(AuthMode::Chatgpt),
            Some(PlanType::Plus),
        ),
        Some(PlanType::Plus),
        /*has_chatgpt_account*/ true,
        /*has_codex_backend_auth*/ true,
    );
    let cached = all_model_presets()
        .into_iter()
        .filter(|preset| preset.model == "gpt-5.5")
        .collect();
    crate::chatwidget::tests::helpers::set_test_model_catalog(&mut app.chat_widget, cached);
    app.model_catalog = app.chat_widget.model_catalog();
}

#[tokio::test]
async fn routing_ready_catalog_enables_reasoning_before_first_prompt() -> Result<()> {
    use codex_app_server_client::AppServerEvent;
    use codex_app_server_protocol::AccountUpdateReason;
    use codex_app_server_protocol::AccountUpdatedNotification;
    use codex_app_server_protocol::AuthMode;
    use codex_protocol::account::PlanType;
    use codex_protocol::openai_models::ReasoningEffort;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;

    for (routing_first, cached) in [(false, true), (true, true), (false, false), (true, false)] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let mut server = start_config_write_test_app_server(&app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
        session.model = "gpt-5.5".into();
        session.reasoning_effort = Some(ReasoningEffort::Medium);

        set_cached_chatgpt_model(&mut app);
        if !cached {
            app.chat_widget
                .clear_account_models(/*except_provider*/ None);
            app.model_catalog = app.chat_widget.model_catalog();
        }
        if !routing_first {
            app.configure_test_session(session.clone());
        }
        let shared = app.model_catalog.default_models();
        while events.try_recv().is_ok() {}
        app.handle_app_server_event(
            &server,
            AppServerEvent::ServerNotification(Box::new(ServerNotification::AccountUpdated(
                AccountUpdatedNotification {
                    reason: Some(AccountUpdateReason::WorkspaceRoutingReady),
                    auth_mode: Some(AuthMode::Chatgpt),
                    plan_type: Some(PlanType::Plus),
                },
            ))),
        )
        .await;
        let request_id = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .expect("routing update requests the model catalog");
        assert_eq!(app.model_catalog.default_models(), shared);

        if routing_first {
            app.configure_test_session(session);
        }
        let request_id = if routing_first && !cached {
            assert!(!app.chat_widget.model_popup_request_is_current(request_id));
            std::iter::from_fn(|| events.try_recv().ok())
                .find_map(|event| match event {
                    AppEvent::FetchModels { request_id } => Some(request_id),
                    _ => None,
                })
                .expect("empty startup catalog gets a replacement request")
        } else {
            request_id
        };
        assert!(app.chat_widget.model_popup_request_is_current(request_id));
        let shortcut =
            |app: &mut App, events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>, key| {
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT));
                std::iter::from_fn(|| events.try_recv().ok())
                    .find(|event| matches!(event, AppEvent::UpdateReasoningEffort(_)))
                    .expect("reasoning shortcut before the first prompt")
            };
        let mut models = all_model_presets();
        if cached {
            let update = shortcut(&mut app, &mut events, '.');
            Box::pin(app.handle_event(&mut tui, &mut server, update)).await?;
            assert_eq!(
                app.chat_widget.current_reasoning_effort(),
                Some(ReasoningEffort::High)
            );

            let model = models
                .iter_mut()
                .find(|preset| preset.model == "gpt-5.5")
                .unwrap();
            model.default_reasoning_effort = ReasoningEffort::Medium;
            model
                .supported_reasoning_efforts
                .retain(|option| option.effort != ReasoningEffort::High);
        }
        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ModelsLoaded {
                request_id,
                result: Ok(models.clone()),
            },
        ))
        .await?;
        assert_eq!(app.model_catalog.models(), models);
        let (key, expected) = if cached {
            // Refresh preserves the explicit selection. With High no longer
            // advertised, the next shortcut steps down from the new default.
            assert_eq!(
                app.chat_widget.current_reasoning_effort(),
                Some(ReasoningEffort::High)
            );
            (',', ReasoningEffort::Low)
        } else {
            ('.', ReasoningEffort::High)
        };
        let update = shortcut(&mut app, &mut events, key);
        Box::pin(app.handle_event(&mut tui, &mut server, update)).await?;
        assert_eq!(app.chat_widget.current_reasoning_effort(), Some(expected));
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn startup_catalog_reply_expires_on_account_or_provider_change() -> Result<()> {
    use codex_app_server_client::AppServerEvent;
    use codex_app_server_protocol::AccountUpdateReason;
    use codex_app_server_protocol::AccountUpdatedNotification;
    use codex_app_server_protocol::AuthMode;
    use codex_protocol::account::PlanType;

    for switch_provider in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let mut server = start_config_write_test_app_server(&app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        set_cached_chatgpt_model(&mut app);
        if switch_provider {
            let catalog = Arc::make_mut(&mut app.model_catalog);
            let initial_provider = catalog.provider().unwrap().to_owned();
            catalog.select_provider("alternate".into());
            catalog.set_models(all_model_presets());
            catalog.select_provider(initial_provider);
            let catalog = app.model_catalog.clone();
            app.chat_widget.refresh_retained_model_catalog(catalog);
        }
        let account_updated = |reason| {
            AppServerEvent::ServerNotification(Box::new(ServerNotification::AccountUpdated(
                AccountUpdatedNotification {
                    reason,
                    auth_mode: Some(AuthMode::Chatgpt),
                    plan_type: Some(PlanType::Plus),
                },
            )))
        };
        while events.try_recv().is_ok() {}
        app.handle_app_server_event(
            &server,
            account_updated(Some(AccountUpdateReason::WorkspaceRoutingReady)),
        )
        .await;
        let stale = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id } => Some(request_id),
                _ => None,
            })
            .expect("initial account catalog request");

        let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
        if switch_provider {
            session.model_provider_id = "alternate".into();
        } else {
            // Account identity can change while the display fields remain identical.
            app.handle_app_server_event(&server, account_updated(/*reason*/ None))
                .await;
        }
        app.configure_test_session(session);

        let current = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::FetchModels { request_id }
                    if app.chat_widget.model_popup_request_is_current(request_id) =>
                {
                    Some(request_id)
                }
                _ => None,
            })
            .expect("new catalog request for the changed account or provider");
        assert!(!app.chat_widget.model_popup_request_is_current(stale));
        assert!(app.chat_widget.model_popup_request_is_current(current));

        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ModelsLoaded {
                request_id: stale,
                result: Ok(all_model_presets()),
            },
        ))
        .await?;
        assert!(app.chat_widget.model_catalog().models().is_empty());

        let fresh = all_model_presets();
        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ModelsLoaded {
                request_id: current,
                result: Ok(fresh.clone()),
            },
        ))
        .await?;
        assert_eq!(app.chat_widget.model_catalog().models(), fresh);
        server.shutdown().await?;
    }
    Ok(())
}
