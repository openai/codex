//! Exercises live catalog routing through the public model/list RPC.

use super::model_list::read_changed_provider;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::TestAppServer;
use app_test_support::write_chatgpt_auth;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ConfigWriteResponse;
use codex_app_server_protocol::LoginAccountResponse;
use codex_app_server_protocol::LogoutAccountResponse;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::ModelListResponse;
use codex_app_server_protocol::ModelProviderConfigWriteResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::WriteStatus;
use codex_config::types::AuthCredentialsStoreMode;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelsResponse;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

fn catalog(slug: &str) -> Result<ModelsResponse> {
    Ok(ModelsResponse {
        models: vec![serde_json::from_value::<ModelInfo>(json!({
            "slug": slug,
            "display_name": slug,
            "supported_reasoning_levels": [],
            "shell_type": "shell_command",
            "visibility": "list",
            "supported_in_api": true,
            "priority": 0,
            "support_verbosity": false,
            "truncation_policy": {"mode": "bytes", "limit": 10000},
            "experimental_supported_tools": []
        }))?],
    })
}

async fn list_models(server: &mut TestAppServer) -> Result<ModelListResponse> {
    server
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: ModelListParams::default(),
        })
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_list_accepts_unchanged_gcp_requirements() -> Result<()> {
    let home = TempDir::new()?;
    std::fs::write(home.path().join("config.toml"), "")?;
    std::fs::write(
        home.path().join("requirements.toml"),
        r#"
model_provider = "gcp"
[model_providers.gcp]
project_id = "managed-project"
location = "us-central1"
"#,
    )?;
    let mut server = TestAppServer::builder()
        .with_mock_chatgpt_backend()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized()
        .await?;

    let initial = list_models(&mut server).await?;
    assert!(!initial.data.is_empty());
    assert_eq!(list_models(&mut server).await?, initial);
    Ok(())
}

async fn sign_in(server: &mut TestAppServer) -> Result<()> {
    let id = server
        .send_login_account_api_key_request("sk-catalog-test")
        .await?;
    let _: LoginAccountResponse = server.read_response(id).await?;
    Ok(())
}

#[test_case("other"; "selection_changes")]
#[test_case("gateway"; "definition_changes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Switching managed provider selection or definition refreshes the catalog in
/// the same server, while invalid requirements still block catalog access.
async fn model_list_follows_changed_provider_without_restart(
    required_selection: &str,
) -> Result<()> {
    let gateway = MockServer::start().await;
    let other = MockServer::start().await;
    for (server, slug) in [(&gateway, "gateway-model"), (&other, "other-model")] {
        Mock::given(method("GET"))
            .and(path_regex(".*/models$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(catalog(slug)?))
            .mount(server)
            .await;
    }
    let home = TempDir::new()?;
    let providers = format!(
        r#"
[model_providers.gateway]
name = "Gateway"
base_url = "{}/v1"
model_catalog_url = "{}/v1/models"
requires_openai_auth = true
[model_providers.other]
name = "Other"
base_url = "{}/v1"
model_catalog_url = "{}/v1/models"
requires_openai_auth = true
"#,
        gateway.uri(),
        gateway.uri(),
        other.uri(),
        other.uri(),
    );
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "model_provider = 'gateway'\n[features]\napi_key_model_discovery = true\n{providers}"
        ),
    )?;
    codex_login::login_with_api_key(
        home.path(),
        "sk-initial-catalog-test",
        AuthCredentialsStoreMode::File,
        codex_login::AuthKeyringBackendKind::default(),
    )?;
    let requirements_path = home.path().join("requirements.toml");
    std::fs::write(
        &requirements_path,
        format!("model_provider = 'gateway'\n{providers}"),
    )?;
    let mut server = TestAppServer::builder()
        .with_mock_chatgpt_backend()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(Duration::from_secs(/*secs*/ 60))
        .await?;

    let initial = list_models(&mut server).await?;
    assert_eq!(
        initial
            .data
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["gateway-model"]
    );
    // A provider selector cannot override a required selection, even before its catalog is cached.
    let id = server
        .send_raw_request("model/list", Some(json!({"modelProvider": "other"})))
        .await?;
    let error = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(error.error.code, -32600);
    assert!(
        other
            .received_requests()
            .await
            .expect("request recording enabled")
            .is_empty()
    );

    let updated_providers = if required_selection == "gateway" {
        providers.replace(&gateway.uri(), &other.uri())
    } else {
        providers.clone()
    };
    let updated = format!("model_provider = '{required_selection}'\n{updated_providers}");
    std::fs::write(&requirements_path, &updated)?;
    sign_in(&mut server).await?;
    let switched = list_models(&mut server).await?;
    assert_eq!(
        switched
            .data
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["other-model"]
    );
    let requests_before = [
        gateway
            .received_requests()
            .await
            .expect("recorded provider requests")
            .len(),
        other
            .received_requests()
            .await
            .expect("recorded provider requests")
            .len(),
    ];
    // A warm catalog must not hide a policy load failure or send to either provider.
    std::fs::write(&requirements_path, "model_provider = []")?;
    let id = server
        .send_raw_request("model/list", Some(json!({})))
        .await?;
    let error = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(error.error.code, -32600);
    assert!(error.error.message.contains("failed to load configuration"));
    assert_eq!(
        [
            gateway
                .received_requests()
                .await
                .expect("recorded provider requests")
                .len(),
            other
                .received_requests()
                .await
                .expect("recorded provider requests")
                .len(),
        ],
        requests_before,
    );
    // Removing the requirement restores the user-configured provider in this process.
    std::fs::remove_file(requirements_path)?;
    sign_in(&mut server).await?;
    assert_eq!(list_models(&mut server).await?, initial);
    Ok(())
}

#[tokio::test]
async fn model_list_follows_active_provider_auth_edit() -> Result<()> {
    let gateway = MockServer::start().await;
    for (token, model) in [("initial-key", "first-model"), ("saved-key", "saved-model")] {
        Mock::given(header("authorization", format!("Bearer {token}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(catalog(model)?))
            .mount(&gateway)
            .await;
    }
    let home = TempDir::new()?;
    let path = home.path().join("config.toml");
    let config = format!(
        r#"model_provider = 'gateway'
[features]
api_key_model_discovery = true
[model_providers.gateway]
name = 'Gateway'
base_url = '{0}'
model_catalog_url = '{0}/models'
env_key = 'GATEWAY_KEY'
[model_providers.other]
name = 'Other'
"#,
        gateway.uri(),
    );
    std::fs::write(&path, &config)?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_managed_config()
        .with_env_overrides(&[
            ("GATEWAY_KEY", Some("initial-key")),
            ("NEW_GATEWAY_KEY", Some("saved-key")),
            ("OPENAI_API_KEY", None),
            ("CODEX_API_KEY", None),
            ("CODEX_ACCESS_TOKEN", None),
            ("OPENAI_FEDERATION_RULE_ID", None),
            ("OPENAI_IDENTITY_TOKEN_FILE", None),
            ("OPENAI_WORKLOAD_IDENTITY_CONTEXT", None),
        ])
        .build_initialized()
        .await?;
    // A thread that names the current default should start the same watch as New Chat.
    let gateway_list = |request_id| ClientRequest::ModelList {
        request_id,
        params: ModelListParams {
            model_provider: Some("gateway".into()),
            ..Default::default()
        },
    };
    let initial: ModelListResponse = server.request(gateway_list).await?;
    assert_eq!(initial.data[0].id, "first-model");

    // Neither an unrelated save nor a rejected edit should pick up this manual change.
    std::fs::write(&path, config.replace("env_key = 'GATEWAY_KEY'", ""))?;
    let id = server
        .send_request(
            "modelProvider/config/write",
            Some(json!({
                "settings": {"type":"customGateway", "providerId": "other", "name": "Renamed"}
            })),
        )
        .await?;
    let _: ModelProviderConfigWriteResponse = server.read_response(id).await?;
    let id = server
        .send_request(
            "modelProvider/config/write",
            Some(json!({
                "settings": {"type":"customGateway", "providerId": "gateway", "baseUrl": "invalid"}
            })),
        )
        .await?;
    server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(
        server.request::<ModelListResponse>(gateway_list).await?,
        initial
    );

    let id = server
        .send_request(
            "modelProvider/config/write",
            Some(json!({"settings": {"type":"customGateway", "providerId": "gateway", "envKey": "NEW_GATEWAY_KEY"}})),
        )
        .await?;
    let _: ModelProviderConfigWriteResponse = server.read_response(id).await?;
    let saved = list_models(&mut server).await?;
    assert_eq!(saved.data[0].id, "saved-model");
    assert_eq!(read_changed_provider(&mut server).await?, "gateway");

    let id = server
        .send_request(
            "modelProvider/default/set",
            Some(json!({"providerId": "other"})),
        )
        .await?;
    let _: ConfigWriteResponse = server.read_response(id).await?;
    let retained: ModelListResponse = server.request(gateway_list).await?;
    assert_eq!(retained, saved);
    // A named read keeps its original provider, but the open default picker
    // still needs to hear that its provider changed.
    assert_eq!(read_changed_provider(&mut server).await?, "other");
    Ok(())
}

#[tokio::test]
async fn model_list_reloads_local_catalog_on_reconnect() -> Result<()> {
    use super::connection_handling_websocket as ws;

    let home = TempDir::new()?;
    std::fs::write(
        home.path().join("config.toml"),
        "model_provider = 'amazon-bedrock'\nmodel_catalog_json = 'catalog.json'",
    )?;
    let path = home.path().join("catalog.json");
    let mut models = catalog("first")?;
    models.models.extend(catalog("second")?.models);
    std::fs::write(&path, serde_json::to_vec(&models)?)?;
    let (_server, addr) = ws::spawn_websocket_server(home.path()).await?;

    let list = || async {
        let mut client = ws::connect_websocket(addr).await?;
        ws::send_initialize_request(&mut client, /*id*/ 1, "catalog_test").await?;
        ws::read_response_for_id(&mut client, /*id*/ 1).await?;
        ws::send_request(
            &mut client,
            "model/list",
            /*id*/ 2,
            Some(json!({"modelProvider": "amazon-bedrock"})),
        )
        .await?;
        let response: ModelListResponse =
            app_test_support::to_response(ws::read_response_for_id(&mut client, /*id*/ 2).await?)?;
        client.close(None).await?;
        Ok::<_, anyhow::Error>(response.data.into_iter().map(|m| m.id).collect::<Vec<_>>())
    };
    assert_eq!(list().await?, ["first", "second"]);

    models.models.extend(catalog("third")?.models);
    std::fs::write(&path, serde_json::to_vec(&models)?)?;
    assert_eq!(list().await?, ["first", "second", "third"]);
    Ok(())
}

/// Warm lists reuse their configuration; a completed login reloads the catalog once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_list_reuses_catalog_until_account_change() -> Result<()> {
    let home = TempDir::new()?;
    let catalog_path = home.path().join("catalog.json");
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog("first-model")?)?)?;
    let mut config = toml::map::Map::new();
    config.insert(
        "model_catalog_json".to_string(),
        toml::Value::String(catalog_path.to_string_lossy().into_owned()),
    );
    std::fs::write(home.path().join("config.toml"), toml::to_string(&config)?)?;
    let mut server = TestAppServer::builder()
        .with_mock_chatgpt_backend()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized()
        .await?;
    let initial = list_models(&mut server).await?;
    assert_eq!(
        initial
            .data
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["first-model"]
    );
    // A full config reload would try to parse this invalid catalog.
    std::fs::write(&catalog_path, "not JSON")?;
    let named: ModelListResponse = server
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: ModelListParams {
                model_provider: Some("openai".into()),
                ..Default::default()
            },
        })
        .await?;
    assert_eq!(named, initial);
    assert_eq!(list_models(&mut server).await?, initial);
    std::fs::write(
        &catalog_path,
        serde_json::to_vec(&catalog("second-model")?)?,
    )?;
    assert_eq!(list_models(&mut server).await?, initial);
    sign_in(&mut server).await?;
    let changed = list_models(&mut server).await?;
    assert_eq!(
        changed
            .data
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["second-model"]
    );
    std::fs::write(
        &catalog_path,
        serde_json::to_vec(&catalog("logged-out-model")?)?,
    )?;
    let id = server.send_logout_account_request().await?;
    let _: LogoutAccountResponse = server.read_response(id).await?;
    assert_eq!(
        list_models(&mut server)
            .await?
            .data
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["logged-out-model"]
    );
    Ok(())
}

/// Account transitions preserve the non-strict startup fallback for malformed user config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_list_preserves_invalid_startup_config_fallback() -> Result<()> {
    let home = TempDir::new()?;
    std::fs::write(home.path().join("config.toml"), "model = [")?;
    let mut server = TestAppServer::builder()
        .with_mock_chatgpt_backend()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(Duration::from_secs(/*secs*/ 60))
        .await?;
    let initial = list_models(&mut server).await?;
    assert!(!initial.data.is_empty());
    sign_in(&mut server).await?;
    let named: ModelListResponse = server
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: ModelListParams {
                model_provider: Some("openai".into()),
                ..Default::default()
            },
        })
        .await?;
    assert!(!named.data.is_empty());
    let id = server.send_logout_account_request().await?;
    let _: LogoutAccountResponse = server.read_response(id).await?;
    assert!(!list_models(&mut server).await?.data.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_list_selects_a_provider_without_replacing_the_startup_catalog() -> Result<()> {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    // Startup refresh and model/list can fetch concurrently from the default provider.
    for (server, slug) in [(&first, "first-model"), (&second, "second-model")] {
        Mock::given(method("GET"))
            .and(path_regex(".*/models$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(catalog(slug)?))
            .mount(server)
            .await;
    }
    let home = TempDir::new()?;
    std::fs::write(home.path().join("config.toml"), "model_provider = 'first'")?;
    let requirements = home.path().join("requirements.toml");
    let providers = format!(
        r#"
[model_providers.first]
name = "First"
base_url = "{}/v1"
requires_openai_auth = true
[model_providers.second]
name = "Second"
base_url = "{}/v1"
requires_openai_auth = true
"#,
        first.uri(),
        second.uri(),
    );
    std::fs::write(
        &requirements,
        format!("allowed_model_providers = ['first']\n{providers}"),
    )?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("chatgpt-access-token").plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized()
        .await?;
    let initial = list_models(&mut server).await?;
    assert_eq!(initial.data.len(), 1);
    assert_eq!(initial.data[0].id, "first-model");
    let cache_path = home.path().join("models_cache.json");
    let initial_cache: ModelsResponse = serde_json::from_slice(&std::fs::read(&cache_path)?)?;

    // Approve the second provider while the first provider's catalog is still cached.
    std::fs::write(
        &requirements,
        format!("allowed_model_providers = ['first', 'second', 'missing.id']\n{providers}"),
    )?;
    let select_second = |request_id| ClientRequest::ModelList {
        request_id,
        params: ModelListParams {
            model_provider: Some("second".into()),
            ..Default::default()
        },
    };
    let selected: ModelListResponse = server.request(select_second).await?;
    assert_eq!(selected.data.len(), 1);
    assert_eq!(selected.data[0].id, "second-model");
    let disk_catalog: ModelsResponse = serde_json::from_slice(&std::fs::read(&cache_path)?)?;
    assert_eq!(disk_catalog, initial_cache);
    assert_eq!(list_models(&mut server).await?, initial);

    let id = server
        .send_request(
            "modelProvider/default/set",
            Some(json!({"providerId": "second"})),
        )
        .await?;
    let saved: ConfigWriteResponse = server.read_response(id).await?;
    assert_eq!(saved.status, WriteStatus::Ok);
    assert_eq!(list_models(&mut server).await?, selected);

    let id = server
        .send_request(
            "modelProvider/default/set",
            Some(json!({"providerId": "missing.id"})),
        )
        .await?;
    let rejected = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(
        rejected.error.data,
        Some(json!({"config_write_error_code": "configRequirementReadonly"}))
    );
    assert!(
        rejected
            .error
            .message
            .contains(r#"[model_providers."missing.id"]"#)
    );
    assert_eq!(list_models(&mut server).await?, selected);
    let id = server
        .send_request(
            "modelProvider/default/set",
            Some(json!({"providerId": "first"})),
        )
        .await?;
    let _: ConfigWriteResponse = server.read_response(id).await?;
    assert_eq!(list_models(&mut server).await?, initial);

    // The named catalog remains usable after policy revokes the saved default.
    std::fs::write(
        &requirements,
        format!("allowed_model_providers = ['second']\n{providers}"),
    )?;
    let after_revocation: ModelListResponse = server.request(select_second).await?;
    assert_eq!(after_revocation, selected);
    Ok(())
}

#[tokio::test]
async fn model_list_reports_an_unconfigured_provider() -> Result<()> {
    let mut server = TestAppServer::builder().build_initialized().await?;
    let id = server
        .send_request(
            "modelProvider/default/set",
            Some(json!({"providerId": "missing"})),
        )
        .await?;
    let rejected = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(
        rejected.error.data,
        Some(json!({"config_write_error_code": "configValidationError"}))
    );
    let id = server
        .send_raw_request("model/list", Some(json!({"modelProvider": "missing"})))
        .await?;
    let error = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(error.error.code, -32600);
    assert_eq!(
        error.error.data,
        Some(json!({"type": "modelProviderNotConfigured", "modelProvider": "missing"}))
    );
    Ok(())
}
