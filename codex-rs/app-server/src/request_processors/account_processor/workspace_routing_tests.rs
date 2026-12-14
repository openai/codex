//! Origin resolution, strict discovery validation, and background read eligibility.

use super::*;
use app_test_support::ChatGptAuthFixture;
use app_test_support::write_chatgpt_auth;
use codex_config::LoaderOverrides;
use codex_config::types::AuthCredentialsStoreMode;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use test_case::test_case;

#[test_case(CloudConfigBundleLoadErrorCode::RequestFailed, "cloud config: request failed"; "request")]
#[test_case(CloudConfigBundleLoadErrorCode::Auth, "cloud config: authentication failed"; "refresh")]
fn cloud_failures_preserve_policy_denials_but_redact_other_messages(
    code: CloudConfigBundleLoadErrorCode,
    redacted: &str,
) {
    let denied = NetworkPolicyDenied::Destination.to_string();
    for (message, expected) in [
        (denied.clone(), denied),
        (
            "destination denied by application network policy: sk-test-private-value".into(),
            redacted.into(),
        ),
    ] {
        let error = io::Error::other(CloudConfigBundleLoadError::new(
            code, /*status_code*/ None, message,
        ));
        assert_eq!(workspace_config_load_reason(&error), expected);
    }
}

async fn routing_processor(
    home: &tempfile::TempDir,
    backend: &wiremock::MockServer,
    api_key: Option<&str>,
) -> anyhow::Result<(Arc<AccountRequestProcessor>, Arc<AtomicUsize>)> {
    use codex_config::CloudConfigBundleLoader;
    use codex_exec_server::EnvironmentManager;
    use codex_login::AuthKeyringBackendKind;

    app_test_support::mount_workspace_routing(backend).await;
    std::fs::write(
        home.path().join("config.toml"),
        format!("chatgpt_base_url = '{}/backend-api'", backend.uri()),
    )?;
    let loads = Arc::new(AtomicUsize::new(/*v*/ 0));
    let calls = Arc::clone(&loads);
    let loader = CloudConfigBundleLoader::from_getter(move || {
        calls.fetch_add(/*val*/ 1, Ordering::SeqCst);
        async { Ok(None) }
    });
    let manager = ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        Vec::new(),
        LoaderOverrides {
            system_requirements_path: Some(home.path().join("requirements.toml")),
            ..LoaderOverrides::without_managed_config_for_tests()
        },
        loader,
    );
    let config = Arc::new(
        manager
            .load_latest_config(Some(home.path().to_path_buf()))
            .await?,
    );
    if let Some(api_key) = api_key {
        codex_login::login_with_api_key(
            home.path(),
            api_key,
            AuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::default(),
        )?;
    }
    let auth_manager = Arc::new(
        AuthManager::new(
            home.path().to_path_buf(),
            /*enable_codex_api_key_env*/ false,
            AuthCredentialsStoreMode::File,
            /*forced_chatgpt_workspace_id*/ None,
            Some(config.chatgpt_base_url.clone()),
            AuthKeyringBackendKind::default(),
            config.auth_config().auth_route_config,
        )
        .await,
    );
    let threads = Arc::new(
        codex_core::test_support::thread_manager_with_models_provider_and_home(
            CodexAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.codex_home.to_path_buf(),
            Arc::new(EnvironmentManager::default_for_tests()),
        ),
    );
    let (sender, _receiver) = tokio::sync::mpsc::channel(16);
    let outgoing = Arc::new(OutgoingMessageSender::new(
        sender,
        codex_analytics::AnalyticsEventsClient::disabled(),
    ));
    let model_catalog = Arc::new(crate::model_catalog::ModelCatalog::new(
        manager.clone(),
        Some(config.cwd.to_path_buf()),
        Arc::clone(&config),
        Arc::clone(&threads),
    ));
    let processor = AccountRequestProcessor::new(
        auth_manager,
        threads,
        outgoing,
        config,
        manager,
        model_catalog,
    );
    Ok((processor, loads))
}

#[test_case(None; "signed_out")]
#[test_case(Some("dummy"); "api_key")]
#[tokio::test]
async fn background_routing_skips_config_until_chatgpt_sign_in(
    api_key: Option<&str>,
) -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let backend = wiremock::MockServer::start().await;
    let (processor, loads) = routing_processor(&home, &backend, api_key).await?;
    let initial_loads = loads.load(Ordering::SeqCst);
    for _ in 0..3 {
        assert!(
            processor
                .read_account_for_background_workspace_routing()
                .await?
                .is_none()
        );
    }
    assert_eq!(loads.load(Ordering::SeqCst), initial_loads);

    processor.read_account(/*request*/ None).await?;
    assert!(loads.load(Ordering::SeqCst) > initial_loads);

    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("access-chatgpt").account_id("account-123"),
        AuthCredentialsStoreMode::File,
    )?;
    assert!(processor.auth_manager.reload().await);
    let initial_loads = loads.load(Ordering::SeqCst);
    let read = processor
        .read_account_for_background_workspace_routing()
        .await?
        .unwrap();
    assert_eq!(
        read.workspace_routing,
        Some(WorkspaceRouting {
            chatgpt_account_id: "account-123".into(),
            backend_origin: "https://chatgpt.com".into(),
            account_routing_override: "NO_CONSTRAINT".into(),
        })
    );
    assert!(loads.load(Ordering::SeqCst) > initial_loads);

    let config_path = home.path().join("config.toml");
    std::fs::write(&config_path, "invalid = [ 'sk-test-private-value',")?;
    let Err(error) = processor
        .read_account_for_background_workspace_routing()
        .await
    else {
        panic!("invalid config must prevent workspace routing");
    };
    let message = error.to_string();
    assert!(
        message.starts_with(&format!(
            "failed to load workspace requirements: invalid configuration at {}:1:",
            config_path.display(),
        )),
        "{message}"
    );
    assert!(!message.contains("sk-test-private-value"), "{message}");
    Ok(())
}

#[tokio::test]
async fn guardian_retry_overrides_survive_routing_rediscovery_after_refresh() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let backend = wiremock::MockServer::start().await;
    let write_token = |token: &str| {
        write_chatgpt_auth(
            home.path(),
            ChatGptAuthFixture::new(token)
                .account_id("account-123")
                .chatgpt_user_id("user-123"),
            AuthCredentialsStoreMode::File,
        )
    };
    write_token("initial-token")?;
    let (processor, _) = routing_processor(&home, &backend, /*api_key*/ None).await?;
    let cached = processor.read_account(/*request*/ None).await?;
    assert!(cached.workspace_routing.is_some());

    // Guardian changes retry limits in memory, leaving the provider on disk unchanged.
    let mut session = processor.config.workspace_routing_session();
    session.model_provider.request_max_retries = Some(1);
    session.model_provider.stream_max_retries = Some(1);
    let request = WorkspaceRoutingRequest {
        provider_base_url: codex_model_provider::CHATGPT_CODEX_BASE_URL.into(),
        chatgpt_base_url: session.chatgpt_base_url.clone(),
        previously_routed: true,
        session: Some(Arc::new(session)),
    };
    write_token("refreshed-token")?;
    processor.auth_manager.reload().await;
    let refreshed = processor.read_account(Some(&request)).await?;
    assert_eq!(refreshed.workspace_routing, cached.workspace_routing);
    assert_eq!(backend.received_requests().await.unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn project_reload_precedes_waiting_for_shared_discovery() -> anyhow::Result<()> {
    use codex_core::config::set_project_trust_level;
    use codex_protocol::config_types::TrustLevel;

    let home = tempfile::tempdir()?;
    let backend = wiremock::MockServer::start().await;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("access-chatgpt").account_id("account-123"),
        AuthCredentialsStoreMode::File,
    )?;
    let (processor, _) = routing_processor(&home, &backend, /*api_key*/ None).await?;
    processor.read_account(/*request*/ None).await?;
    let workspace = tempfile::tempdir()?;
    let cwd = workspace.path().canonicalize()?;
    std::fs::create_dir(cwd.join(".git"))?;
    std::fs::create_dir(cwd.join(".codex"))?;
    set_project_trust_level(home.path(), &cwd, TrustLevel::Trusted)?;
    let config = processor
        .config_manager
        .load_latest_config(Some(cwd.clone()))
        .await?;
    let request = WorkspaceRoutingRequest {
        provider_base_url: codex_model_provider::CHATGPT_CODEX_BASE_URL.into(),
        chatgpt_base_url: config.chatgpt_base_url.clone(),
        previously_routed: true,
        session: Some(Arc::new(config.workspace_routing_session())),
    };

    // Force a miss while another caller owns discovery for the current key.
    let key = {
        let mut cache = processor.workspace_routing.lock().await;
        let entry = cache.as_mut().expect("warmed workspace route");
        let key = entry.key.clone();
        entry.key.effective_chatgpt_base_url = "https://stale.example".into();
        key
    };
    let fetch = Arc::new(WorkspaceRoutingFetch {
        discovery: Semaphore::new(/*permits*/ 1),
        routing: Mutex::new(/*t*/ None),
    });
    processor
        .workspace_routing_fetches
        .lock()
        .await
        .insert(key, Arc::downgrade(&fetch));
    let _busy = fetch.discovery.acquire().await?;

    // A malformed file makes the reload observable without sleeping. Waiting
    // for the permit first would hit DiscoveryTimeout instead.
    std::fs::write(cwd.join(".codex/config.toml"), "model = [")?;
    assert!(matches!(
        processor.read_account(Some(&request)).await,
        Err(AccountReadError::Routing(
            WorkspaceRoutingError::RequirementsReload(_)
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn workspace_routing_reuses_project_config_only_on_cache_hits() -> anyhow::Result<()> {
    use codex_core::config::set_project_trust_level;
    use codex_protocol::config_types::TrustLevel;

    let home = tempfile::tempdir()?;
    let backend = wiremock::MockServer::start().await;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("access-chatgpt").account_id("account-123"),
        AuthCredentialsStoreMode::File,
    )?;
    let (processor, _) = routing_processor(&home, &backend, /*api_key*/ None).await?;
    let cached = processor.read_account(/*request*/ None).await?;
    assert!(cached.workspace_routing.is_some());

    let workspace = tempfile::tempdir()?;
    let cwd = workspace.path().canonicalize()?;
    std::fs::create_dir(cwd.join(".git"))?;
    std::fs::create_dir(cwd.join(".codex"))?;
    set_project_trust_level(home.path(), &cwd, TrustLevel::Trusted)?;
    let user = home.path().join("config.toml");
    let original = std::fs::read_to_string(&user)?;
    let selected = format!("default_permissions = 'project'\n{original}");
    std::fs::write(&user, &selected)?;
    let instructions = cwd.join(".codex/instructions.md");
    std::fs::write(&instructions, "project instructions")?;
    let project = cwd.join(".codex/config.toml");
    std::fs::write(
        &project,
        r#"model = "project-model"
model_instructions_file = "instructions.md"
permissions.project.filesystem.":workspace_roots" = "write"
features.runtime_agent_instances = { enabled = true, mode = "dual_header" }
"#,
    )?;
    let manager = &processor.config_manager;
    let config = manager.load_latest_config(Some(cwd.clone())).await?;
    let request = WorkspaceRoutingRequest {
        provider_base_url: codex_model_provider::CHATGPT_CODEX_BASE_URL.into(),
        chatgpt_base_url: config.chatgpt_base_url.clone(),
        previously_routed: true,
        session: Some(Arc::new(config.workspace_routing_session())),
    };
    let read = || processor.read_account(Some(&request));
    let session = request.session.as_deref();
    let snapshot = || manager.load_workspace_routing_config(session, FromSession);

    // The file can be unavailable even though reading the config layers is fast.
    std::fs::remove_file(&instructions)?;
    assert!(snapshot().await.is_err());
    assert_eq!(read().await?.workspace_routing, cached.workspace_routing);
    std::fs::write(&instructions, "project instructions")?;

    // Removing both the profile and its selection requires a fresh read.
    std::fs::write(&user, original)?;
    std::fs::remove_file(&project)?;
    assert_eq!(read().await?.workspace_routing, cached.workspace_routing);
    std::fs::write(&project, "model = [")?;
    assert!(matches!(
        read().await,
        Err(AccountReadError::Routing(
            WorkspaceRoutingError::RequirementsLoad(_)
        ))
    ));

    // With a compatible snapshot, a hit skips the broken file. A new URL forces discovery.
    std::fs::write(&user, &selected)?;
    assert_eq!(read().await?.workspace_routing, cached.workspace_routing);
    std::fs::write(&user, "chatgpt_base_url = [")?;
    assert!(snapshot().await.is_err());
    let updated_url = "https://updated.example/backend-api";
    std::fs::write(
        &user,
        selected.replace(&config.chatgpt_base_url, updated_url),
    )?;
    let updated = snapshot().await?;
    assert_eq!(updated.chatgpt_base_url, updated_url);
    assert_eq!(updated.model.as_deref(), Some("project-model"));
    assert_eq!(updated.runtime_auth_mode, config.runtime_auth_mode);
    assert!(matches!(
        read().await,
        Err(AccountReadError::Routing(
            WorkspaceRoutingError::RequirementsReload(_)
        ))
    ));

    // Current requirements still constrain the session's project settings.
    std::fs::write(
        home.path().join("requirements.toml"),
        "[features.runtime_agent_instances]\nenabled = true\nmode = 'assertion_only'",
    )?;
    std::fs::write(&user, &selected)?;
    assert!(read().await.is_err());
    let error = snapshot().await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let message = error.to_string();
    assert!(
        message.contains("features.runtime_agent_instances.mode"),
        "{message}"
    );
    Ok(())
}

#[test_case(Some("https://custom.example/backend-api/"), "NO_CONSTRAINT", "https://custom.example"; "configured_only")]
#[test_case(None, "https://gov.chatgpt.com", "https://gov.chatgpt.com"; "discovered_only")]
#[test_case(Some("https://GOV.chatgpt.com:443/backend-api/"), "https://gov.chatgpt.com", "https://gov.chatgpt.com"; "matching_effective_port")]
#[test_case(Some("https://example.com:8443/backend-api/"), "https://example.com:8443", "https://example.com:8443"; "custom_port")]
#[test_case(None, "NO_CONSTRAINT", "https://chatgpt.com"; "existing_default")]
fn resolves_origins(required: Option<&str>, discovered: &str, expected: &str) {
    let entry = serde_json::from_value(serde_json::json!({
        "id": "workspace", "workspace_backend_origin": discovered,
        "account_routing_override": "NO_CONSTRAINT",
    }))
    .unwrap();
    assert_eq!(
        resolve_routing(entry, required, "https://chatgpt.com/backend-api/").unwrap(),
        WorkspaceRouting {
            chatgpt_account_id: "workspace".into(),
            backend_origin: expected.into(),
            account_routing_override: "NO_CONSTRAINT".into(),
        }
    );
}

#[test_case(Some("https://GOV.chatgpt.com:443/backend-api/"), "https://chatgpt.com/backend-api/"; "required_gov")]
#[test_case(None, "https://gov.chatgpt.com/backend-api/"; "effective_gov")]
fn rejects_commercial_workspace_on_government_backend(required: Option<&str>, effective: &str) {
    let entry = serde_json::from_value(serde_json::json!({
        "id": "workspace", "workspace_backend_origin": "NO_CONSTRAINT",
        "account_routing_override": "NO_CONSTRAINT",
    }))
    .unwrap();
    assert_eq!(
        resolve_routing(entry, required, effective),
        Err(AccountReadError::Routing(
            WorkspaceRoutingError::GovernmentWorkspaceRequired
        ))
    );
}

#[test_case("https://other.example/backend-api/", "https://gov.chatgpt.com"; "host_conflict")]
#[test_case("http://gov.chatgpt.com/backend-api/", "https://gov.chatgpt.com"; "scheme_conflict")]
#[test_case("https://gov.chatgpt.com:444/backend-api/", "https://gov.chatgpt.com"; "port_conflict")]
fn rejects_conflicting_origins(required: &str, discovered: &str) {
    let entry = serde_json::from_value(serde_json::json!({
        "id": "workspace", "workspace_backend_origin": discovered,
        "account_routing_override": "us_cr",
    }))
    .unwrap();
    assert!(resolve_routing(entry, Some(required), "https://chatgpt.com").is_err());
}

#[test_case(serde_json::json!(null), serde_json::json!("us_cr"), WorkspaceRoutingError::MissingBackendOrigin; "null_origin")]
#[test_case(serde_json::json!("NO_CONSTRAINT"), serde_json::json!(null), WorkspaceRoutingError::InvalidRoutingOverride; "null_routing")]
#[test_case(serde_json::json!(""), serde_json::json!("us_cr"), WorkspaceRoutingError::InvalidBackendUrl; "empty_origin")]
#[test_case(serde_json::json!("https://example.com/backend-api/"), serde_json::json!("us_cr"), WorkspaceRoutingError::BackendIsNotOrigin; "origin_with_path")]
#[test_case(serde_json::json!("https://example.com?query"), serde_json::json!("us_cr"), WorkspaceRoutingError::BackendIsNotOrigin; "origin_with_query")]
#[test_case(serde_json::json!("https://example.com#fragment"), serde_json::json!("us_cr"), WorkspaceRoutingError::BackendIsNotOrigin; "origin_with_fragment")]
#[test_case(serde_json::json!("https://user:pass@example.com"), serde_json::json!("us_cr"), WorkspaceRoutingError::InvalidBackendOrigin; "credentials")]
#[test_case(serde_json::json!("http://example.com"), serde_json::json!("us_cr"), WorkspaceRoutingError::InvalidBackendOrigin; "insecure_origin")]
#[test_case(serde_json::json!("NO_CONSTRAINT"), serde_json::json!("unknown"), WorkspaceRoutingError::InvalidRoutingOverride; "unknown_routing")]
#[test_case(serde_json::json!("NO_CONSTRAINT"), serde_json::json!(""), WorkspaceRoutingError::InvalidRoutingOverride; "empty_routing")]
fn rejects_invalid_discovery(backend: Value, routing: Value, expected: WorkspaceRoutingError) {
    let entry = serde_json::from_value(serde_json::json!({
        "id": "workspace", "workspace_backend_origin": backend, "account_routing_override": routing,
    }))
    .unwrap();
    assert_eq!(
        resolve_routing(
            entry,
            /*required_chatgpt_base_url*/ None,
            "https://chatgpt.com"
        ),
        Err(AccountReadError::Routing(expected))
    );
}

#[test]
fn unrestricted_discovery_uses_effective_custom_backend() {
    let entry = serde_json::from_value(serde_json::json!({
        "id": "workspace", "workspace_backend_origin": "NO_CONSTRAINT", "account_routing_override": "us",
    })).unwrap();
    assert_eq!(
        resolve_routing(
            entry,
            /*required_chatgpt_base_url*/ None,
            "https://custom.example:8443/backend-api/"
        )
        .unwrap(),
        WorkspaceRouting {
            chatgpt_account_id: "workspace".into(),
            backend_origin: "https://custom.example:8443".into(),
            account_routing_override: "us".into(),
        }
    );
}
