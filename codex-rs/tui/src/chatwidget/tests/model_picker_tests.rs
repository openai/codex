//! Model-family presentation at constrained sizes and with configured list bindings.

use super::app_server::configured_thread_session;
use super::*;
use crate::AppServerTarget;
use crate::RemoteAppServerEndpoint;
use crate::status::remote_connection::remote_connection_status_value;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn model_picker_explains_an_older_local_server_catalog() {
    let (mut chat, _events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    let client = "0.177.3";
    let server = Some("0.157.0");
    let endpoint = RemoteAppServerEndpoint::UnixSocket {
        socket_path: AbsolutePathBuf::relative_to_current_dir("daemon.sock").unwrap(),
    };
    let local = AppServerTarget::LocalDaemon {
        endpoint: endpoint.clone(),
        allow_embedded_fallback: true,
    };

    // Discovery supplies a live version before ownership has been checked.
    chat.remote_connection = remote_connection_status_value(&local, server);
    let version_only = chat.model_menu_warning_line(client);
    insta::assert_snapshot!(
        version_only.as_ref().unwrap(),
        @"Older server v0.157.0 may list fewer models than CLI v0.177.3."
    );
    chat.remote_connection.as_mut().unwrap().is_managed_daemon = true;
    insta::assert_snapshot!(
        chat.model_menu_warning_line(client).unwrap(),
        @"Older server v0.157.0 may list fewer models than CLI v0.177.3. To update, see /daemon."
    );
    chat.set_feature_enabled(Feature::DaemonUpdates, /*enabled*/ false);
    assert_eq!(chat.model_menu_warning_line(client), version_only);
    chat.set_feature_enabled(Feature::DaemonUpdates, /*enabled*/ true);

    // Returning from Cloud rebuilds the local status without copying ownership.
    chat.remote_connection = remote_connection_status_value(&AppServerTarget::Cloud, server);
    assert_eq!(chat.model_menu_warning_line(client), None);
    chat.remote_connection = remote_connection_status_value(&local, server);
    assert_eq!(chat.model_menu_warning_line(client), version_only);

    chat.set_model("gpt-reserve");
    assert_eq!(chat.model_menu_warning_line(client), None);
    chat.set_model("gpt-5.5");
    chat.local_settings.tui.show_server_version_notice = false;
    assert_eq!(chat.model_menu_warning_line(client), None);
    chat.local_settings.tui.show_server_version_notice = true;
    assert_eq!(chat.model_menu_warning_line("0.0.0"), None);
    for version in [None, Some("vunknown"), Some("v0.177.3"), Some("v0.178.0")] {
        chat.remote_connection.as_mut().unwrap().version = version.map(str::to_owned);
        assert_eq!(chat.model_menu_warning_line(client), None);
    }
    chat.remote_connection =
        remote_connection_status_value(&AppServerTarget::Remote { endpoint }, server);
    assert_eq!(chat.model_menu_warning_line(client), None);
    chat.remote_connection = remote_connection_status_value(&AppServerTarget::Embedded, server);
    assert_eq!(chat.model_menu_warning_line(client), None);
}

#[tokio::test]
async fn model_picker_compact_hint_and_actions_follow_configured_bindings() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    keymap.list.accept = vec![key_hint::plain(KeyCode::F(3))];
    keymap.list.cancel = vec![key_hint::plain(KeyCode::F(2))];
    chat.bottom_pane.set_keymap_bindings(&keymap);
    chat.open_all_models_popup();
    let popup = render_bottom_popup(&chat, /*width*/ 40);
    assert_eq!(popup.lines().last().unwrap().trim(), "f3 select · f2 back");
    chat.handle_key_event(KeyEvent::from(KeyCode::F(3)));
    assert_matches!(rx.try_recv(), Ok(AppEvent::OpenReasoningPopup { .. }));
    chat.handle_key_event(KeyEvent::from(KeyCode::F(2)));
    assert!(chat.no_modal_or_popup_active());
}

#[tokio::test]
async fn model_picker_opens_after_discovery_populates_an_empty_catalog() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    let presets = chat.model_catalog.models().to_vec();
    Arc::make_mut(&mut chat.model_catalog).set_models(Vec::new());
    chat.open_model_popup();
    let loading = render_bottom_popup(&chat, /*width*/ 80);
    let loading_title = loading.lines().find(|line| line.contains("Loading models"));
    insta::assert_snapshot!(loading_title.unwrap().trim(), @"Loading models…");
    let obsolete = chat.model_popup_request_id.unwrap();
    assert!(chat.welcome_models().is_none());
    chat.handle_key_event(KeyCode::Esc.into());
    assert!(chat.no_modal_or_popup_active());
    chat.open_model_popup();
    assert!(!chat.on_models_loaded(obsolete, Ok(presets.clone())));
    let request_id = chat.model_popup_request_id.unwrap();
    assert!(chat.on_models_loaded(request_id, Ok(presets)));
    assert!(chat.welcome_models().is_some());
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("model_selection_popup", popup);
}

#[tokio::test]
async fn model_picker_keeps_choices_session_only_until_the_new_source_is_verified() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.model = "old-endpoint-model".into();
    preset.supported_reasoning_efforts.clear();
    preset.default_reasoning_effort = ReasoningEffortConfig::Medium;
    let id = chat.config.model_provider_id.clone();
    let mut old = chat.config.model_providers[&id].clone();
    old.base_url = Some("https://old.example/v1".into());
    let catalogs = crate::model_catalog::ProviderCatalogs::new(
        Some(id.clone()),
        vec![preset.clone()],
        Some(&old),
    );
    // /new discarded the stale rows, but /model receives them again.
    catalogs.insert(Some(id.clone()), Vec::new(), /*definition*/ None);
    chat.model_catalog = Arc::new(ModelCatalog::from_catalogs(catalogs.clone()));
    chat.open_model_popup();
    let request = chat.model_popup_request_id.unwrap();
    assert!(chat.on_models_loaded(request, Ok(vec![preset.clone()])));
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    let hint = popup.lines().find(|line| line.contains("Changes apply"));
    insta::assert_snapshot!(hint.unwrap().trim(), @"Changes apply only to this session.");
    while events.try_recv().is_ok() {}
    chat.handle_key_event(KeyCode::Enter.into());
    let AppEvent::OpenReasoningPopup { model } = events.try_recv().unwrap() else {
        panic!("expected model selection");
    };
    chat.open_reasoning_popup(model);
    assert_matches!(events.try_recv(), Ok(AppEvent::SelectSessionModel { .. }));

    let definition = chat.config.model_providers.get(&id);
    catalogs.insert(Some(id), vec![preset.clone()], definition);
    Arc::make_mut(&mut chat.model_catalog).set_models(vec![preset]);
    assert!(!chat.provider_requires_session_selection());
}

#[tokio::test]
async fn daybreak_refresh_releases_queued_input_only_after_the_current_lookup_finishes() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.status_account_display = Some(StatusAccountDisplay::ApiKey);
    chat.set_feature_enabled(Feature::CliDaybreak, /*enabled*/ true);
    chat.set_feature_enabled(Feature::ApiKeyCyberAccessPrograms, /*enabled*/ true);
    chat.set_daybreak_enabled(/*enabled*/ true);
    chat.refresh_account_scoped_models();
    let stale = chat.model_popup_request_id.unwrap();
    assert!(chat.queue_user_message("queued prompt".into()));
    chat.refresh_account_scoped_models();
    let current = chat.model_popup_request_id.unwrap();

    chat.on_models_loaded(stale, Ok(Vec::new()));
    assert_eq!(chat.queued_user_message_texts(), ["queued prompt"]);
    chat.on_models_loaded(current, Err("discovery timed out".into()));
    assert_matches!(next_submit_op(&mut ops), Op::UserTurn { .. });
    assert!(chat.queued_user_message_texts().is_empty());
}

#[tokio::test]
async fn model_picker_restores_provider_models_and_ignores_late_replies() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    let mut session = configured_thread_session(ThreadId::new());
    session.model_provider_id = "openai".into();
    let defaults = chat.model_catalog.models().to_vec();
    let mut alternate = defaults[0].clone();
    alternate.model = "alternate-only".into();
    let alternate = vec![alternate];

    chat.handle_thread_session(session.clone());
    chat.open_model_popup();
    let stale = chat.model_popup_request_id.unwrap();
    let mut other = session.clone();
    other.thread_id = ThreadId::new();
    other.model_provider_id = "alternate".into();
    chat.handle_thread_session(other.clone());
    assert!(chat.model_popup_request_id.is_some());
    chat.open_model_popup();
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Loading models"));
    assert_eq!(chat.model_catalog.provider(), Some("alternate"));
    let current = chat.model_popup_request_id.unwrap();
    assert!(chat.on_models_loaded(current, Ok(alternate.clone())));
    assert!(!chat.model_catalog.is_default_provider());
    assert_eq!(chat.model_catalog.default_models(), defaults);

    while events.try_recv().is_ok() {}
    chat.handle_thread_session(session.clone());
    assert!(chat.model_popup_request_id.is_none());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::SyncModelCatalog))
    );
    assert!(!chat.on_models_loaded(stale, Ok(alternate.clone())));
    assert_eq!(chat.model_catalog.models(), defaults);
    chat.handle_thread_session(other);
    assert_eq!(chat.model_catalog.models(), alternate);
    assert!(chat.model_popup_request_id.is_none());
    chat.open_model_popup();
    assert!(chat.model_popup_request_id.is_some());

    chat.clear_account_models(/*except_provider*/ None);
    assert!(chat.model_catalog.models().is_empty());
    chat.handle_thread_session(session);
    assert!(chat.model_catalog.models().is_empty());
}

#[tokio::test]
async fn first_remote_thread_checks_the_catalog_provider_not_the_local_default() {
    for provider in [Some("remote"), None] {
        let (mut chat, _events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_params_mode = crate::ThreadParamsMode::Remote;
        chat.has_chatgpt_account = true;
        let mut preset = get_available_model(&chat, "gpt-5.5");
        chat.model_catalog = Arc::new(ModelCatalog::new(
            vec![preset.clone()],
            provider.map(str::to_owned),
        ));
        preset.description = "Updated model details".into();
        chat.refresh_account_scoped_models();
        let request = chat.model_popup_request_id.expect("startup refresh");
        let mut session = configured_thread_session(ThreadId::new());
        session.model_provider_id = provider
            .unwrap_or(&chat.config.model_provider_id)
            .to_owned();
        chat.handle_thread_session(session);

        assert_eq!(
            chat.on_models_loaded(request, Ok(vec![preset])),
            provider.is_some()
        );
    }
}

#[tokio::test]
async fn switching_threads_restarts_a_pending_refresh_for_the_same_provider() {
    let (mut chat, _events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    set_chatgpt_auth(&mut chat);
    chat.handle_thread_session(configured_thread_session(ThreadId::new()));
    let cached = chat.model_catalog.models().to_vec();
    assert!(!cached.is_empty());
    chat.refresh_account_scoped_models();
    let stale = chat.model_popup_request_id.unwrap();

    chat.handle_thread_session(configured_thread_session(ThreadId::new()));
    let current = chat.model_popup_request_id.expect("replacement refresh");
    assert_eq!(chat.model_catalog.models(), cached);
    let mut refreshed = cached;
    refreshed[0].description = "Updated model details".into();
    assert!(!chat.on_models_loaded(stale, Ok(refreshed.clone())));
    assert!(chat.on_models_loaded(current, Ok(refreshed.clone())));
    assert_eq!(chat.model_catalog.models(), refreshed);
}

#[tokio::test]
async fn legacy_remote_picker_keeps_the_server_catalog_unscoped() {
    let (mut chat, _events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Remote;
    let preset = get_available_model(&chat, "gpt-5.5");
    chat.model_catalog = Arc::new(ModelCatalog::new(
        vec![preset.clone()],
        /*provider*/ None,
    ));
    let mut session = configured_thread_session(ThreadId::new());
    session.model_provider_id = "alternate".into();
    chat.handle_thread_session(session);
    assert!(chat.welcome_models().is_none());
    chat.open_model_popup();
    assert_eq!(chat.model_catalog.provider(), None);
    assert_eq!(chat.model_catalog.models(), &[preset]);
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("unscoped_remote_model_picker", popup);
}

#[tokio::test]
async fn initial_session_catalog_refresh_restores_reasoning_shortcuts() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(Some("gpt-5.5")).await;
    set_chatgpt_auth(&mut chat);
    let presets = chat.model_catalog.models().to_vec();
    chat.clear_account_models(/*except_provider*/ None);
    chat.refresh_account_scoped_models();
    let stale = chat.model_popup_request_id.unwrap();

    let mut session = configured_thread_session(ThreadId::new());
    session.model = "gpt-5.5".into();
    session.reasoning_effort = Some(ReasoningEffortConfig::Medium);
    chat.handle_thread_session(session);
    assert!(!chat.on_models_loaded(stale, Ok(presets.clone())));
    let current = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::FetchModels { request_id } if request_id != stale => Some(request_id),
            _ => None,
        })
        .expect("replacement catalog request");
    assert!(chat.on_models_loaded(current, Ok(presets)));

    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            AppEvent::UpdateReasoningEffort(Some(ReasoningEffortConfig::High))
        ))
    );
}
