//! Provider browsing through loading, startup attachment, nested views, and dismissal.
#![cfg(test)]

use super::*;
use crate::app::tests::make_test_app_with_channels;
use crate::app::tests::test_thread_session;
use crate::chatwidget::tests::render_bottom_popup;
use crate::config_panel::ConfigEditor;
use crate::config_panel::ConfigEditorHandoff;
use crate::config_panel::ResumeCurrentAvailability;
use crate::config_update::EffectiveConfig;
use crate::model_catalog::ModelCatalog;
use crate::model_catalog::ModelListWarning;
use crate::test_support::provider_catalog;
use crate::tui::TuiEvent;
use crate::tui::test_support::make_test_tui;
use codex_app_server_client::TypedRequestError;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ReasoningEffort;
use color_eyre::eyre::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

async fn next_provider_event(rx: &mut UnboundedReceiver<AppEvent>) -> Event {
    loop {
        if let AppEvent::Provider(event) = rx.recv().await.expect("open event channel") {
            return event;
        }
    }
}

#[tokio::test]
async fn loading_survives_initial_attachment_and_refreshes_under_an_overlay() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.chat_widget.open_config_panel();
    let handoff = ConfigEditorHandoff::new(
        ConfigEditor::ModelProviders,
        crate::key_hint::plain(KeyCode::Enter),
    );
    handoff.mark_activation_inactive();
    app.chat_widget
        .open_config_editor(handoff, ResumeCurrentAvailability::Available);
    assert!(app.chat_widget.thread_id().is_none());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    let loaded = next_provider_event(&mut events).await;
    let session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    app.configure_test_session_quiet(session);
    app.chat_widget.show_selection_view(SelectionViewParams {
        view_id: Some("test_overlay"),
        items: vec![back()],
        ..Default::default()
    });
    handle(&mut app, &mut tui, &server, loaded);
    assert!(app.chat_widget.active_view_is("test_overlay"));
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    assert!(app.chat_widget.active_view_is(LIST_VIEW));
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    assert!(matches!(app.overlay, Some(Overlay::Static(_))));
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Char('q').into()),
    )?;
    assert!(app.overlay.is_none());
    assert!(app.chat_widget.active_view_is(LIST_VIEW));

    // A late result cannot replace a new loading popup after Back and reopen.
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    let (view, load) = loading();
    app.chat_widget.show_selection_view(view);
    handle(&mut app, &mut tui, &server, load);
    let stale = next_provider_event(&mut events).await;
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let (view, _load) = loading();
    app.chat_widget.show_selection_view(view);
    handle(&mut app, &mut tui, &server, stale);
    assert!(app.chat_widget.active_view_is(LOADING_VIEW));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_views_show_reported_endpoints_and_ids_outside_the_catalog() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let provider = ModelProviderSummary {
        id: "openai".into(),
        name: "OpenAI".into(),
        can_edit: false,
        base_url: Some(
            "https://example.test/organization/deployment/region/service/openai/v1".into(),
        ),
        settings: ProviderSettings::OpenAi,
    };
    let page = ModelProviderListResponse {
        data: vec![provider],
        default_provider_id: "lmstudio".into(),
        can_change_default: true,
    };
    app.thread_views
        .current_mut()
        .chat_widget
        .show_selection_view(list(
            Some("ollama"),
            Arc::new(Catalog {
                backend: server.backend_id(),
                page,
            }),
            /*client_override*/ None,
            &app.keymap.list,
            /*notice*/ None,
        ));
    insta::assert_snapshot!(
        "provider_list",
        render_bottom_popup(&app.chat_widget, /*width*/ 80)
    );

    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    let Some(Overlay::Static(pager)) = &mut app.overlay else {
        panic!("expected provider details pager");
    };
    let mut terminal = Terminal::new(TestBackend::new(/*width*/ 48, /*height*/ 9))?;
    terminal.draw(|frame| pager.render(frame.area(), frame.buffer_mut()))?;
    let first_page = terminal.backend().to_string();
    pager.handle_event(&mut tui, TuiEvent::Key(KeyCode::PageDown.into()))?;
    terminal.draw(|frame| pager.render(frame.area(), frame.buffer_mut()))?;
    insta::assert_snapshot!(
        "openai_provider_details",
        format!("{first_page}\n{}", terminal.backend())
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn space_saves_once_retries_and_preserves_the_current_chat() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        r#"model_providers.gateway = { name = "Example Gateway", base_url = "http://127.0.0.1:9/v1" }"#,
    )?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    session.model_provider_id = "test-provider".into();
    let original = session.model_provider_id.clone();
    app.configure_test_session_quiet(session);
    let (view, load) = loading();
    app.chat_widget.show_selection_view(view);
    handle(&mut app, &mut tui, &server, load);
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );

    // Disconnection after the picker opened must release its write guard for retry.
    app.chat_widget.handle_key_event(KeyCode::Home.into());
    app.reconnect.offline = true;
    app.chat_widget.handle_key_event(KeyCode::Char(' ').into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    app.reconnect.offline = false;
    while !app.chat_widget.active_view_is(LIST_VIEW) {
        handle(
            &mut app,
            &mut tui,
            &server,
            next_provider_event(&mut events).await,
        );
    }
    let retried = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    assert!(retried.contains("Could not save provider: Reconnect"));
    assert!(!app.model_catalog.provider_may_have_changed());

    app.chat_widget.handle_key_event(KeyCode::Home.into());
    app.chat_widget.handle_key_event(KeyCode::Char(' ').into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    // The spawned RPC cannot run until this current-thread test yields.
    write::Write::Default {
        id: "openai".into(),
        name: "OpenAI".into(),
    }
    .start(&mut app, &server);
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event, AppEvent::InsertHistoryCell(cell) if cell.display_lines(/*width*/ 100)[0]
            .to_string().contains("A provider change is already saving."))
    }));

    // Wait for the RPC without dispatching its completion on the original event channel.
    let backend = server.backend_id();
    assert!(
        matches!(&*app.provider_writes[&backend].lock().await, crate::model_catalog::ProviderChange::Selected { id, .. } if id == "gateway")
    );
    let other = ModelCatalog::new(Vec::new(), /*provider*/ None)
        .for_backend(BackendId::new(), &mut app.provider_writes);
    assert!(!other.provider_may_have_changed());
    let reconnected = ModelCatalog::new(Vec::new(), /*provider*/ None)
        .for_backend(backend, &mut app.provider_writes);
    assert!(reconnected.provider_may_have_changed());
    app.chat_widget.show_selection_view(SelectionViewParams {
        view_id: Some("test_overlay"),
        items: vec![back()],
        ..Default::default()
    });
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    assert_eq!(app.chat_widget.model_picker_unavailable(), None);
    assert!(!app.chat_widget.model_catalog().is_default_provider());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    assert!(app.chat_widget.active_view_is("test_overlay"));
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    app.chat_widget.handle_key_event(KeyCode::Home.into());
    assert_eq!(app.chat_widget.config_ref().model_provider_id, original);
    insta::assert_snapshot!(
        "saved_default_provider",
        render_bottom_popup(&app.chat_widget, /*width*/ 100)
    );

    // Switch back, then dismiss the picker before the save result is delivered.
    app.chat_widget.handle_key_event(KeyCode::End.into());
    app.chat_widget.handle_key_event(KeyCode::Up.into());
    app.chat_widget.handle_key_event(KeyCode::Char(' ').into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    let cell = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .last()
        .expect("provider selection in history");
    insta::assert_snapshot!(cell.display_lines(/*width*/ 160)[0].to_string(), @"• New chats will use OpenAI. Run /new to start one.");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn model_discovery_warnings_are_visible_and_failure_is_once_per_switch() {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.configure_test_thread_quiet(ThreadId::new());
    let catalog = app.chat_widget.model_catalog();
    catalog.select_default_for_test("gateway");
    catalog.select_default_for_test("openai");
    app.finish_model_discovery(Some(ModelListWarning::Unavailable));
    app.finish_model_discovery(Some(ModelListWarning::Unavailable));
    app.finish_model_discovery(Some(ModelListWarning::SourceChanged));
    let warnings = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) if !cell.warning_entries().is_empty() => {
                Some(cell.display_lines(/*width*/ 160)[0].to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    insta::assert_snapshot!(warnings.join("\n"), @r"
    ⚠ Couldn't load models from OpenAI. Using your saved model, gpt-test. Try /model to refresh.
    ⚠ OpenAI settings changed. The model list may be out of date. Restart Codex to refresh /model.
    ");
}

#[tokio::test]
async fn provider_switch_uses_the_gateway_default_for_new_chats() -> Result<()> {
    use crate::app::session_lifecycle::FreshSessionStart;
    use codex_app_server_protocol::CustomGatewaySettingsParams;
    use codex_app_server_protocol::ModelProviderConfigWriteParams;
    use codex_app_server_protocol::ProviderSettingsPatch;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let gateway = wiremock::MockServer::start().await;
    let path = app.config.codex_home.join("config.toml");
    std::fs::write(
        &path,
        format!(
            r#"
model = "previous-model"
model_reasoning_effort = "high"
features.api_key_model_discovery = true
[model_providers.gateway]
name = "Example Gateway"
base_url = "{url}/v1"
model_catalog_url = "{url}/v1/models"
experimental_bearer_token = "test"
"#,
            url = gateway.uri(),
        ),
    )?;
    let paths = codex_arg0::Arg0DispatchPaths {
        #[cfg(target_os = "linux")]
        codex_linux_sandbox_exe: Some(core_test_support::find_codex_linux_sandbox_exe()?),
        ..Default::default()
    };
    let mut server = Box::pin(crate::start_embedded_app_server_for_test(
        &app.config,
        paths,
    ))
    .await?;
    app.bind_test_backend(server.backend_id());
    // A second TUI shares the server but keeps its own pre-switch catalog.
    let (mut peer, _events, _ops) = make_test_app_with_channels().await;
    let mut peer_server = server.request_view();
    let bootstrap = peer_server.bootstrap_for_new_thread(&app.config).await?;
    peer.bind_account(&peer_server, bootstrap);

    app.chat_widget.show_selection_view(SelectionViewParams {
        view_id: Some(LIST_VIEW),
        items: vec![back()],
        ..Default::default()
    });
    write::Write::Default {
        id: "gateway".into(),
        name: "Example Gateway".into(),
    }
    .start(&mut app, &server);
    // /new can race the queued save notification or return from another backend
    // after a bootstrap with the old provider. Neither may leak the previous model.
    let written = next_provider_event(&mut events).await;
    let initial = server.bootstrap_for_new_thread(&app.config).await?;
    app.bind_account(&server, initial);
    // The catalog is unavailable on the first /new. Keep the saved model for
    // that chat, then retry on the same connection after the gateway recovers.
    let (config, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(config.model.as_deref(), Some("previous-model"));
    assert_eq!(choices.model, None);
    assert_eq!(
        choices.provider_warning,
        Some(ModelListWarning::Unavailable)
    );
    wiremock::Mock::given(wiremock::matchers::path("/v1/models"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(provider_catalog("gateway-model")?),
        )
        .mount(&gateway)
        .await;
    let (_, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(choices.model.as_deref(), Some("gateway-model"));
    handle(&mut app, &mut tui, &server, written);

    let (snapshot, settings, choices) = peer.load_new_session_config(&peer_server).await?;
    assert!(!peer.model_catalog.is_default_provider());
    // A second change after config/read must not pair the gateway model with OpenAI.
    let saved = std::fs::read_to_string(&path)?;
    let mut changed: toml::Value = toml::from_str(&saved)?;
    changed["model_provider"] = "openai".into();
    std::fs::write(&path, toml::to_string(&changed)?)?;
    let (started, _) = Box::pin(peer_server.start_thread_with_environment(
        crate::session_start::SessionStartConfig {
            local_settings: &settings,
            config: &snapshot,
        },
        crate::app_server_session::ThreadStartChoices::Launch(&choices),
        /*session_start_source*/ None,
        /*remote_cwd_override*/ None,
        /*selected_profile*/ None,
        crate::app_server_session::CloudThreadStart::Project(None),
    ))
    .await?;
    assert_eq!(started.session.model_provider_id, "gateway");
    assert_eq!(started.session.model, "gateway-model");
    std::fs::write(&path, saved)?;

    Box::pin(app.start_fresh_session(
        &mut tui,
        &mut server,
        FreshSessionStart::PreserveCurrentView(None),
        /*initial_user_message*/ None,
        /*new_thread_name*/ None,
    ))
    .await;
    app.drain_active_thread_events(&mut tui).await?;
    assert_eq!(app.chat_widget.config_ref().model_provider_id, "gateway");
    assert_eq!(app.chat_widget.current_model(), "gateway-model");
    assert_eq!(
        app.chat_widget.current_reasoning_effort(),
        Some(ReasoningEffort::Medium)
    );
    assert!(app.chat_widget.model_catalog().is_default_provider());
    assert_eq!(app.chat_widget.model_picker_unavailable(), None);
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path)?)?;
    assert_eq!(saved["model"].as_str(), Some("previous-model"));
    assert_eq!(saved["model_reasoning_effort"].as_str(), Some("high"));

    // Command Center also needs the provider and fallback model for titles.
    let prior = app.chat_widget.thread_id();
    crate::legacy_core::config::set_project_trust_level(
        &app.config.codex_home,
        app.config.cwd.as_path(),
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(std::io::Error::other)?;
    server.catalogs.clear();
    tui.pause_events();
    Box::pin(app.new_agents_overview_session(&mut tui, &mut server, /*cwd*/ None)).await?;
    assert_ne!(app.chat_widget.thread_id(), prior);
    assert!(
        matches!(&app.provider_fallback, Some(crate::app_server_session::ProviderModelFallback {
        provider, model,
    }) if provider == "gateway" && model == "gateway-model")
    );

    // After a restart /new has a bootstrap catalog but no in-memory provider write.
    *app.provider_writes[&server.backend_id()].lock().await =
        crate::model_catalog::ProviderChange::Unchanged;
    // Another client repoints the gateway between the prefetch and config/read.
    server.prefetch_model_list(&config);
    let mut repointed = config.clone();
    let provider = repointed.model_providers.get_mut("gateway").unwrap();
    provider.base_url = Some(format!("{}/other", gateway.uri()));
    let bootstrap = server.bootstrap_for_new_thread(&repointed).await?;
    // Retaining the scoped rows during a routing refresh must preserve their original source.
    let mut retained = ModelCatalog::from_catalogs(server.catalogs.clone());
    retained.clear_models(Some("gateway"));
    retained.restore_routing_models();
    let defaults = serde_json::from_value(json!({}))?;
    let fallback = |cfg| server.provider_fallback(cfg, "gateway", &defaults);
    assert!(fallback(&repointed).is_none());
    assert!(fallback(&config).is_some());
    let mut preset = bootstrap.available_models[0].clone();
    app.bind_account(&server, bootstrap);
    // The first /new after an outage must retry even without a local provider write.
    server.catalogs.clear();
    let (fresh, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(fresh.model.as_deref(), Some("gateway-model"));
    assert_eq!(choices.model.as_deref(), Some("gateway-model"));
    assert_eq!(choices.effort, Some(json!("medium")));

    app.harness_overrides.model = Some("explicit-model".into());
    let (_, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(choices.model.as_deref(), Some("explicit-model"));
    app.harness_overrides.model = None;

    // An external config edit can leave the running server serving its old
    // catalog. Even a picker refresh and a second /new must preserve the pin.
    let config_text = std::fs::read_to_string(&path)?;
    let mut external: toml::Value = toml::from_str(&config_text)?;
    external["model"] = "external-model".into();
    let mut rotated = external.clone();
    rotated["model_providers"]["gateway"]["experimental_bearer_token"] = "other-account".into();
    external["model_providers"]["gateway"]["base_url"] =
        format!("{}/external", gateway.uri()).into();
    for settings in [&external, &external, &rotated] {
        std::fs::write(&path, toml::to_string(settings)?)?;
        server.catalogs.insert(
            Some("gateway".into()),
            vec![preset.clone()],
            /*definition*/ None,
        );
        let (config, _, choices) = app.load_new_session_config(&server).await?;
        assert_eq!(config.model.as_deref(), Some("external-model"));
        assert_eq!(choices.model, None);
        assert_eq!(
            choices.provider_warning,
            Some(ModelListWarning::SourceChanged)
        );
    }
    std::fs::write(&path, config_text)?;

    // A peer on the same server edits the endpoint behind this ID. The next
    // /new must fetch the new definition even with a populated cache.
    preset.model = "old-endpoint-model".into();
    preset.is_default = true;
    server.catalogs.insert(
        Some("gateway".into()),
        vec![preset],
        fresh.model_providers.get("gateway"),
    );
    let update = ModelProviderConfigWriteParams {
        settings: ProviderSettingsPatch::CustomGateway(CustomGatewaySettingsParams {
            provider_id: Some("gateway".into()),
            base_url: Some(Some(format!("{}/new", gateway.uri()))),
            ..Default::default()
        }),
    };
    let result = rpc::write_provider(&peer_server.request_handle(), update)
        .await
        .map_err(std::io::Error::other)?;
    assert!(matches!(result, rpc::ProviderWrite::Saved(_)));
    let (_, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(choices.model.as_deref(), Some("gateway-model"));
    assert_eq!(choices.provider_warning, None);

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_switch_uses_only_the_current_file_catalog() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let file = app.config.codex_home.as_path().join("project.json");
    std::fs::write(
        &file,
        serde_json::to_vec(&provider_catalog("project-model")?)?,
    )?;
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        format!(
            r#"model = "previous-model"
model_provider = "gateway"
model_catalog_json = {file:?}
[model_providers.gateway]
name = "Gateway"
base_url = "http://127.0.0.1:9/v1"
experimental_bearer_token = "test"
"#
        ),
    )?;
    let file_config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    // Exercise startup without needing a console handle on Windows.
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&file_config)).await?;
    let bootstrap = server.bootstrap_for_new_thread(&file_config).await?;
    let mut preset = bootstrap.available_models[0].clone();
    app.bind_account(&server, bootstrap);
    let (config, settings, choices) = app.load_new_session_config(&server).await?;
    let started = Box::pin(crate::app_server_session::start_thread_with_request_handle(
        server.request_handle(),
        &settings,
        config,
        server.thread_params_mode(),
        /*remote_cwd_override*/ None,
        server.thread_tool_transport(),
        choices,
    ))
    .await?;
    assert_eq!(started.session.model, "project-model");
    assert_eq!(
        started.session.reasoning_effort,
        Some(ReasoningEffort::Medium)
    );

    // Ignore a stale server default that is absent from the current file.
    preset.model = "stale-model".into();
    preset.is_default = true;
    server.catalogs.insert(
        Some("gateway".into()),
        vec![preset],
        file_config.model_providers.get("gateway"),
    );
    let (_, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(choices.model, None);

    // The file can change before the server refreshes its copy.
    std::fs::write(
        &file,
        serde_json::to_vec(&provider_catalog("stale-model")?)?,
    )?;
    let (_, _, choices) = app.load_new_session_config(&server).await?;
    assert_eq!(choices.model, None);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_fallback_requires_a_missing_pin_and_a_reliable_default() -> Result<()> {
    let (app, _events, _ops) = make_test_app_with_channels().await;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut stock = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    stock.is_default = true;
    let mut no_default = stock.clone();
    no_default.is_default = false;
    let mut blank = stock.clone();
    blank.model = "  ".into();
    let defaults: EffectiveConfig = serde_json::from_value(json!({"config": {}}))?;
    let alias = "private-alias";
    let explicit = Some("https://chatgpt.com/models");
    // Stock-only OpenAI rows may be a bundled fallback unless a catalog URL is explicit.
    for (url, pin, row, expected) in [
        (None, alias, &stock, None),
        (explicit, alias, &stock, Some(&stock)),
        (explicit, stock.model.as_str(), &stock, None),
        (explicit, alias, &no_default, None),
        (explicit, alias, &blank, None),
    ] {
        let mut config = app.config.clone();
        config.model = Some(pin.into());
        let provider = config.model_providers.get_mut("openai").unwrap();
        provider.model_catalog_url = url.map(Into::into);
        server
            .catalogs
            .insert(Some("openai".into()), vec![row.clone()], Some(provider));
        let fallback = server.provider_fallback(&config, "openai", &defaults.config);
        assert_eq!(fallback.as_ref(), expected);
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_switch_preserves_aliases_when_discovery_is_inconclusive() -> Result<()> {
    let (app, _events, _ops) = make_test_app_with_channels().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    server.catalogs.bootstrap_provider = Some("gateway".into());
    // Replay the two named model/list results locally. The effective settings
    // below describe an HTTPS gateway with optional discovery.
    let mut catalog = codex_models_manager::bundled_models_response()?;
    let catalog_path = app.config.codex_home.as_path().join("gateway-models.json");
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        format!(
            r#"
model_catalog_json = {catalog_path:?}
[model_providers.gateway]
name = "Gateway"
base_url = "http://127.0.0.1:9/v1"
"#
        ),
    )?;
    let defaults = |url: &str| {
        serde_json::from_value::<EffectiveConfig>(serde_json::json!({
            "config": {
                "model": "private-alias",
                "model_provider": "gateway",
                "model_providers": {"gateway": {"name": "Gateway", "base_url": url}}
            }
        }))
    };
    let launch = async |defaults: &EffectiveConfig| {
        let mut config = app.config.clone();
        app.new_session_execution(&mut config, &server, &app.local_settings, Some(defaults))
            .await
    };

    let mut remote = defaults("https://gateway.example/v1")?;
    let bundled = launch(&remote).await?;
    assert_eq!((bundled.model, bundled.provider_warning), (None, None));

    // The next /new must discover the recovered catalog, even if its default
    // is also a bundled slug.
    catalog.models.retain(|model| {
        model.supported_in_api
            && model.visibility == codex_protocol::openai_models::ModelVisibility::List
    });
    catalog.models.truncate(1);
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    assert_eq!(
        launch(&remote).await?.model,
        Some(catalog.models[0].slug.clone())
    );

    // The same gateway can add a saved alias after the TUI cached its default.
    let mut alias = catalog.models[0].clone();
    alias.slug = "private-alias".into();
    catalog.models.push(alias);
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    assert_eq!(launch(&remote).await?.model, None);

    // A failed refresh also keeps a newly saved model missing from the cache.
    remote.config.model = Some("another-alias".into());
    std::fs::write(&catalog_path, b"invalid catalog")?;
    assert_eq!(launch(&remote).await?.model, None);
    remote.config.model = Some("private-alias".into());

    // The whole bundle plus a gateway-only default is a real provider catalog.
    let mut gateway = catalog.models[0].clone();
    gateway.slug = "gateway-only".into();
    gateway.priority = i32::MIN;
    catalog = codex_models_manager::bundled_models_response()?;
    catalog.models.push(gateway);
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    assert_eq!(
        launch(&remote).await?.model.as_deref(),
        Some("gateway-only")
    );

    // Explicit model and effort flags take precedence independently.
    remote.config.model_reasoning_effort = Some(ReasoningEffort::High);
    for (flags, expected) in [
        (json!({"model":"private-alias"}), (None, None)),
        (
            json!({"model_reasoning_effort":"high"}),
            (Some("gateway-only"), Some(json!("high"))),
        ),
    ] {
        remote.layers = Some(vec![json!({"name":{"type":"sessionFlags"},"config":flags})]);
        let choices = launch(&remote).await?;
        assert_eq!((choices.model.as_deref(), choices.effort), expected);
    }
    remote.layers = None;
    remote
        .config
        .additional
        .insert("model_catalog_json".into(), "project-models.json".into());
    for saved in [Some("private-alias".into()), None] {
        remote.config.model = saved;
        let choices = launch(&remote).await?;
        assert_eq!(choices.model, None);
        assert!(choices.provider_fallback.is_none());
    }
    assert_eq!(
        launch(&defaults("http://127.0.0.1:9/v1")?).await?.model,
        None
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn only_ambiguous_write_failures_invalidate_the_model_catalog() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_protocol::JSONRPCErrorError;

    let rejected = Ok(Err(JSONRPCErrorError {
        code: -32602,
        message: "Rejected".into(),
        data: None,
    }));
    let overridden = Ok(Ok(serde_json::json!({
        "status": "okOverridden", "version": "1", "filePath": std::env::temp_dir().join("config.toml")
    })));
    let disconnected = Err(std::io::Error::other("connection lost"));
    let unreadable = Ok(Ok(serde_json::Value::Null));
    let unknown_method = Ok(Err(JSONRPCErrorError {
        code: -32600,
        message: "Invalid request: unknown variant `modelProvider/default/set`".into(),
        data: None,
    }));
    for (reply, stale, upgrade) in [
        (rejected, false, false),
        (overridden, false, false),
        (disconnected, true, false),
        (unreadable, true, false),
        (unknown_method, false, true),
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let (client, mut commands, _server_events) = CloudClient::channel(/*capacity*/ 1);
        let backend = BackendId::new();
        let revision = matches!(&reply, Ok(Ok(value)) if value["status"] == "okOverridden")
            .then(|| app.model_catalog.select_default_for_test("openai"));
        let server = AppServerSession::new(
            backend,
            AppServerClient::Cloud(client),
            crate::app_server_session::ThreadParamsMode::Remote,
        );
        app.chat_widget.show_selection_view(SelectionViewParams {
            view_id: Some(LIST_VIEW),
            items: vec![back()],
            ..Default::default()
        });
        write::Write::Default {
            id: "gateway".into(),
            name: "Example Gateway".into(),
        }
        .start(&mut app, &server);
        let command = commands.recv().await.expect("config write");
        let codex_app_server_client::CloudOperation::Request(request) = command.operation else {
            panic!("expected a provider selection request");
        };
        assert!(
            matches!(*request, codex_app_server_protocol::ClientRequest::ModelProviderDefaultSet { params, .. }
            if params.provider_id == "gateway")
        );
        command
            .response
            .send(reply)
            .expect("write is awaiting a response");
        let written = next_provider_event(&mut events).await;
        assert!(matches!(written, Event::Written(_)));
        handle(&mut app, &mut make_test_tui().unwrap(), &server, written);
        if let Some(revision) = revision {
            assert_eq!(app.model_catalog.provider_revision(), Some(revision));
            assert!(app.model_catalog.is_default_provider());
            assert!(
                matches!(next_provider_event(&mut events).await, Event::Load { notice: Some(message), .. } if message.contains("higher-priority setting"))
            );
            continue;
        }
        if upgrade {
            assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                matches!(event, AppEvent::InsertHistoryCell(cell) if cell.display_lines(/*width*/ 120)[0].to_string().contains("Update the connected app server to change the default model provider."))
            }));
        }
        let reconnected = ModelCatalog::new(Vec::new(), /*provider*/ None)
            .for_backend(backend, &mut app.provider_writes);
        assert_eq!(reconnected.provider_may_have_changed(), stale);
    }
}

fn last_model_request(events: &mut UnboundedReceiver<AppEvent>) -> uuid::Uuid {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::FetchModels { request_id } => Some(request_id),
            _ => None,
        })
        .last()
        .expect("model request")
}

#[tokio::test]
async fn endpoint_edits_expire_unscoped_models_and_pending_requests() {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let models = app.model_catalog.default_models();
    let unscoped = Arc::new(ModelCatalog::new(models.clone(), /*provider*/ None));
    app.chat_widget
        .refresh_retained_model_catalog(Arc::clone(&unscoped));
    app.chat_widget.refresh_account_scoped_models();
    let stale = last_model_request(&mut events);

    app.chat_widget.cancel_provider_model_requests("gateway");
    unscoped.clear_provider_models("gateway");
    assert!(!app.chat_widget.on_models_loaded(stale, Ok(models)));
    assert!(unscoped.models().is_empty());
    assert!(unscoped.default_models().is_empty());
}

#[tokio::test]
async fn endpoint_edits_invalidate_models_only_if_they_may_have_committed() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_protocol::CustomGatewaySettingsParams;
    use codex_app_server_protocol::GatewayAuth;
    use codex_app_server_protocol::JSONRPCErrorError;
    use codex_app_server_protocol::ModelProviderConfigWriteParams;
    use codex_app_server_protocol::ProviderSettingsPatch;

    let provider = ModelProviderSummary {
        id: "gateway".into(),
        name: "Office".into(),
        can_edit: true,
        base_url: Some("https://office.example.test/v1".into()),
        settings: ProviderSettings::CustomGateway {
            auth: GatewayAuth::None,
        },
    };
    let params = ModelProviderConfigWriteParams {
        settings: ProviderSettingsPatch::CustomGateway(CustomGatewaySettingsParams {
            provider_id: Some(provider.id.clone()),
            base_url: Some(Some("https://new.example.test/v1".into())),
            ..Default::default()
        }),
    };
    let error = |code| {
        Ok(Err(JSONRPCErrorError {
            code,
            message: "Save failed".into(),
            data: None,
        }))
    };
    let rename = ModelProviderConfigWriteParams {
        settings: ProviderSettingsPatch::CustomGateway(CustomGatewaySettingsParams {
            provider_id: Some(provider.id.clone()),
            name: Some("New label".into()),
            ..Default::default()
        }),
    };
    let saved = || Ok(Ok(serde_json::json!({ "provider": provider })));
    for (selected, patch, reply, invalidate) in [
        ("gateway", &rename, Some(saved()), false),
        ("gateway", &params, Some(saved()), true),
        (
            "gateway",
            &params,
            Some(Err(std::io::Error::other("connection lost"))),
            true,
        ),
        (
            "gateway",
            &params,
            Some(Ok(Ok(serde_json::Value::Null))),
            true,
        ),
        ("gateway", &params, Some(error(-32603)), true),
        ("gateway", &params, Some(error(-32602)), false),
        ("gateway", &params, None, false), // Offline.
        ("other", &params, Some(error(-32603)), true),
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.reconnect.offline = reply.is_none();
        let previous = app.model_catalog.select_default_for_test(selected);
        let models = app.model_catalog.models().to_vec();
        let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
        session.model_provider_id = provider.id.clone();
        app.configure_test_session_quiet(session);
        assert!(
            app.chat_widget
                .on_models_loaded(last_model_request(&mut events), Ok(models.clone()))
        );
        app.chat_widget.refresh_account_scoped_models();
        let stale = last_model_request(&mut events);
        let (client, mut commands, _server_events) = CloudClient::channel(/*capacity*/ 1);
        let server = AppServerSession::new(
            BackendId::new(),
            AppServerClient::Cloud(client),
            crate::app_server_session::ThreadParamsMode::Remote,
        );
        app.chat_widget.show_selection_view(SelectionViewParams {
            view_id: Some(editor::VIEW_ID),
            items: vec![back()],
            ..Default::default()
        });
        write::Write::Settings(Box::new((
            Draft::new(Some(provider.clone()), &[]),
            patch.clone(),
        )))
        .start(&mut app, &server);
        let mut other_view = (*app.chat_widget.model_catalog()).clone();
        other_view.select_provider(provider.id.clone());
        if let Some(reply) = reply {
            let command = commands.recv().await.expect("endpoint edit");
            command.response.send(reply).expect("pending edit");
        }
        assert!(matches!(
            next_provider_event(&mut events).await,
            Event::Written(_)
        ));
        // Only an edit to the selected provider should change its revision.
        let current = app.model_catalog.provider_revision().unwrap();
        assert_eq!(current != previous, invalidate && selected == provider.id);
        // Check the cache even if the completion event is lost.
        assert_eq!(app.model_catalog.default_models(), models);
        assert_eq!(
            app.chat_widget.model_popup_request_is_current(stale),
            patch == &rename
        );
        assert!(!app.chat_widget.on_models_loaded(stale, Ok(models.clone())));
        let catalog = app.chat_widget.model_catalog();
        let expected = if invalidate {
            &[][..]
        } else {
            models.as_slice()
        };
        assert_eq!(catalog.models(), expected);
        assert_eq!(other_view.models(), expected);
        assert_eq!(
            &*catalog.catalogs.models(&Some(provider.id.clone())),
            expected
        );
        if invalidate {
            app.chat_widget.open_model_popup();
            assert!(app.chat_widget.active_view_is("model-loading"));
        }
    }
}

#[test]
fn unsupported_list_method_explains_server_compatibility() {
    for (code, message) in [
        (-32601, "Method not found"),
        (
            -32600,
            "Invalid request: unknown variant `modelProvider/list`",
        ),
    ] {
        let error = TypedRequestError::Server {
            method: "modelProvider/list".into(),
            source: codex_app_server_protocol::JSONRPCErrorError {
                code,
                message: message.into(),
                data: None,
            },
        };
        assert_eq!(
            rpc::request_error(error),
            "Update the connected app server to browse model providers."
        );
    }
}

#[tokio::test]
async fn list_opened_before_first_attachment_shows_the_attached_provider() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let (view, event) = loading();
    app.chat_widget.show_selection_view(view);
    handle(&mut app, &mut tui, &server, event);
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 100)
            .contains("Current chat: No active chat")
    );

    let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    session.model_provider_id = "ollama".into();
    app.configure_test_session_quiet(session);
    assert!(app.chat_widget.active_view_is(LOADING_VIEW));
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("Current chat: ollama"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn adding_a_custom_provider_saves_to_the_server_and_preserves_the_default() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = make_test_tui()?;
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        r#"model_providers.seed = { name = "Existing", env_key = "CATALOG_KEY" }"#,
    )?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let (view, load) = loading();
    app.chat_widget.show_selection_view(view);
    handle(&mut app, &mut tui, &server, load);
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    // Open the existing gateway's scrollable details and enter its editor.
    app.chat_widget.handle_key_event(KeyCode::End.into());
    app.chat_widget.handle_key_event(KeyCode::Up.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    let Some(Overlay::Static(pager)) = &mut app.overlay else {
        panic!("expected provider details pager");
    };
    let mut terminal = Terminal::new(TestBackend::new(/*width*/ 72, /*height*/ 12))?;
    terminal.draw(|frame| pager.render(frame.area(), frame.buffer_mut()))?;
    insta::assert_snapshot!("editable_provider_details", terminal.backend());
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Enter.into()),
    )?;
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    assert!(app.chat_widget.active_view_is(editor::VIEW_ID));
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 72).contains("Existing"));
    app.chat_widget.handle_key_event(KeyCode::Esc.into());

    app.chat_widget.handle_key_event(KeyCode::End.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    handle(
        &mut app,
        &mut tui,
        &server,
        next_provider_event(&mut events).await,
    );
    let chat = &mut app.chat_widget;
    insta::assert_snapshot!(render_bottom_popup(chat, /*width*/ 72), @r"
    Create a custom provider or gateway

    › Name*  Team gateway
      Base URL*  https://gateway.example/v1
      API key variable  $TEAM_API_KEY
      Save

    * Required
    Enter the environment variable name on the app server.
    tab move · enter next/save · esc back
    ");
    for value in ["Team gateway", "https://gateway.example.test/v1"] {
        chat.handle_paste(value.into());
        chat.handle_key_event(KeyCode::Enter.into());
    }
    chat.handle_paste("CAT".into());
    chat.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert!(render_bottom_popup(chat, /*width*/ 19).contains("$CATALOG_KEY"));
    chat.handle_key_event(KeyCode::Tab.into());
    chat.handle_key_event(KeyCode::Enter.into());
    // Process the write, its completion, and the subsequent catalog reload.
    for _ in 0..4 {
        handle(
            &mut app,
            &mut tui,
            &server,
            next_provider_event(&mut events).await,
        );
    }
    let list = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    assert!(list.contains("Team gateway"));
    assert!(list.contains("Default for new chats: openai"));
    server.shutdown().await?;
    Ok(())
}
