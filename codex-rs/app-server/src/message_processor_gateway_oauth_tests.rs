//! Exercise gateway sign-in and managed-provider checks through JSON-RPC with a mock keyring.

use super::ConnectionSessionState;
use super::MessageProcessor;
use super::message_processor_tracing_tests::TEST_CONNECTION_ID;
use super::message_processor_tracing_tests::build_test_processor;
use super::message_processor_tracing_tests::read_response;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::transport::AppServerTransport;
use anyhow::Result;
use codex_app_server_protocol::GatewayOAuthLoginResponse;
use codex_app_server_protocol::GatewayOAuthReadResponse;
use codex_app_server_protocol::GatewayOAuthStatus;
use codex_app_server_protocol::InitializeResponse;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::ServerNotification;
use codex_config::LoaderOverrides;
use codex_core::config::ConfigBuilder;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::test_support::seed_gateway_auth;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_string_contains;
use wiremock::matchers::method;
use wiremock::matchers::path;

async fn send_request(
    processor: &Arc<MessageProcessor>,
    session: &Arc<ConnectionSessionState>,
    request: serde_json::Value,
) {
    processor
        .process_request(
            TEST_CONNECTION_ID,
            serde_json::from_value(request).expect("JSON-RPC request"),
            &AppServerTransport::Stdio,
            Arc::clone(session),
        )
        .await;
}

#[test_case(false; "default provider")]
#[test_case(true; "explicit non-default provider")]
#[tokio::test]
async fn gateway_oauth_login_updates_existing_requests(selected: bool) -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("code=accepted"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600
        })))
        .expect(/*r*/ 1)
        .mount(&server)
        .await;
    let home = TempDir::new()?;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "gateway"
[model_providers.gateway]
name = "OpenAI"
requires_openai_auth = true
base_url = "{url}/v1"
wire_api = "responses"
[model_providers.gateway.gateway_oauth]
authorization_url = "{url}/authorize"
device_authorization_url = "{url}/devicecode"
token_url = "{url}/token"
client_id = "app-server-login-success"
delivery = {{ kind = "header", name = "X-Gateway-Authorization" }}
"#,
            url = server.uri()
        ),
    )?;
    let config = Arc::new(
        ConfigBuilder::default()
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .codex_home(home.path().to_path_buf())
            .build()
            .await?,
    );
    let auth_manager = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("primary"),
        home.path().to_path_buf(),
    );
    let observer = seed_gateway_auth(
        &config.model_provider,
        &auth_manager,
        json!({
            "access_token": "old-access", "refresh_token": "old-refresh", "expires_at": null,
        }),
    );
    assert_eq!(observer.resolve_access_token().await?, "old-access");
    let provider = codex_model_provider::create_model_provider(
        config.model_provider.clone(),
        Some(Arc::clone(&auth_manager)),
    );
    assert_eq!(
        provider
            .api_auth()
            .await?
            .apply_auth_headers(http::HeaderMap::new())
            .await?["x-gateway-authorization"],
        "Bearer old-access"
    );
    let (processor, mut outgoing) = build_test_processor(config, auth_manager).await;
    let session = Arc::new(ConnectionSessionState::new(
        crate::transport::ConnectionOrigin::Stdio,
    ));
    send_request(
        &processor,
        &session,
        json!({
            "id": 1, "method": "initialize", "params": {
                "clientInfo": {"name": "gateway-test", "version": "1"}
            }
        }),
    )
    .await;
    let _: InitializeResponse = read_response(&mut outgoing, /*request_id*/ 1).await;
    // Existing request consumers retain the gateway when the default changes.
    if selected {
        let path = home.path().join("config.toml");
        let text = std::fs::read_to_string(&path)?;
        std::fs::write(
            path,
            text.replace(
                "model_provider = \"gateway\"",
                "model_provider = \"openai\"",
            ),
        )?;
    }
    let params = selected.then(|| json!({"modelProvider": "gateway"}));
    send_request(
        &processor,
        &session,
        json!({"id": 2, "method": "account/gatewayOAuth/login", "params": params}),
    )
    .await;
    let authorization_url = timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            let envelope = outgoing
                .recv()
                .await
                .expect("outgoing channel open during login");
            if let OutgoingEnvelope::ToConnection {
                connection_id,
                message: OutgoingMessage::AppServerNotification(notification),
                ..
            } = envelope
                && let ServerNotification::GatewayOAuthChanged(changed) = notification.notification
                && let Some(url) = changed.auth_url
            {
                assert_eq!(connection_id, TEST_CONNECTION_ID);
                return url;
            }
        }
    })
    .await?;
    let query = url::Url::parse(&authorization_url)?
        .query_pairs()
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    let mut callback = url::Url::parse(&query["redirect_uri"])?;
    callback
        .query_pairs_mut()
        .append_pair("code", "accepted")
        .append_pair("state", &query["state"]);
    codex_login::default_client::create_client_without_request_logging()
        .get(callback.as_str())
        .send()
        .await?
        .error_for_status()?;
    let response: GatewayOAuthLoginResponse = read_response(&mut outgoing, /*request_id*/ 2).await;
    assert_eq!(response, GatewayOAuthLoginResponse { prompt: None });
    send_request(
        &processor,
        &session,
        json!({"id": 3, "method": "account/gatewayOAuth/read", "params": params}),
    )
    .await;
    let response: GatewayOAuthReadResponse = read_response(&mut outgoing, /*request_id*/ 3).await;
    assert_eq!(
        response,
        GatewayOAuthReadResponse {
            provider_id: "gateway".to_string(),
            provider_name: "OpenAI".to_string(),
            required: true,
            supports_device_auth: true,
            status: Some(GatewayOAuthStatus::Succeeded),
            error: None,
        }
    );
    assert_eq!(observer.resolve_access_token().await?, "new-access");
    assert_eq!(
        provider
            .api_auth()
            .await?
            .apply_auth_headers(http::HeaderMap::new())
            .await?["x-gateway-authorization"],
        "Bearer new-access"
    );
    processor.shutdown_threads().await;
    processor.drain_background_tasks().await;
    Ok(())
}

#[tokio::test]
async fn gateway_oauth_model_list_checks_requirements_before_refreshing_token() -> Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "access_token": "refreshed", "expires_in": 3600,
        })))
        .mount(&server)
        .await;
    let home = TempDir::new()?;
    let mut config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    config.model_provider_id = "gateway".into();
    config.model_provider = toml::from_str(&format!(
        r#"
name = "Gateway"
base_url = "{url}/v1"
[gateway_oauth]
authorization_url = "{url}/authorize"
token_url = "{url}/token"
client_id = "app-server-requirements-test"
delivery = {{ kind = "header", name = "X-Gateway-Authorization" }}
"#,
        url = server.uri(),
    ))?;
    let auth_manager = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("primary"),
        home.path().to_path_buf(),
    );
    let _gateway = seed_gateway_auth(
        &config.model_provider,
        &auth_manager,
        json!({"access_token": "expired", "refresh_token": "old-refresh", "expires_at": 0}),
    );
    let (processor, mut outgoing) = build_test_processor(Arc::new(config), auth_manager).await;
    let session = Arc::new(ConnectionSessionState::new(
        crate::transport::ConnectionOrigin::Stdio,
    ));
    send_request(
        &processor,
        &session,
        json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "gateway-test", "version": "1"},
            "capabilities": {"explicitGatewayOauth": true},
        }}),
    )
    .await;
    let _: InitializeResponse = read_response(&mut outgoing, /*request_id*/ 1).await;
    std::fs::write(
        home.path().join("requirements.toml"),
        "model_provider = 'openai'",
    )?;
    send_request(
        &processor,
        &session,
        json!({"id": 2, "method": "model/list", "params": {}}),
    )
    .await;
    let error = timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            if let OutgoingEnvelope::ToConnection {
                message: OutgoingMessage::Error(error),
                ..
            } = outgoing
                .recv()
                .await
                .expect("outgoing channel open during request")
            {
                break error.error;
            }
        }
    })
    .await?;
    assert_eq!(
        error,
        JSONRPCErrorError {
            code: -32600,
            message: codex_app_server_protocol::ModelProviderError::ModelProviderPolicyConflict {
                model_provider: "gateway".into(),
                required_model_provider: "openai".into(),
            }
            .to_string(),
            data: Some(serde_json::to_value(
                codex_app_server_protocol::ModelProviderError::ModelProviderPolicyConflict {
                    model_provider: "gateway".into(),
                    required_model_provider: "openai".into(),
                }
            )?),
        }
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    processor.shutdown_threads().await;
    processor.drain_background_tasks().await;
    Ok(())
}

#[test]
fn provider_status_requires_all_sign_ins_to_succeed() {
    use crate::gateway_oauth_notifications::provider_status;
    use codex_login::GatewayAuthStatus::Failed;
    use codex_login::GatewayAuthStatus::NotReady;
    use codex_login::GatewayAuthStatus::Started;
    use codex_login::GatewayAuthStatus::Succeeded;

    let denied = Failed {
        message: "Access denied".into(),
    };
    assert_eq!(provider_status([denied.clone(), Started]), Some(Started));
    assert_eq!(provider_status([denied.clone(), NotReady]), Some(denied));
    assert_eq!(provider_status([Succeeded, NotReady]), Some(NotReady));
    assert_eq!(provider_status([Succeeded, Succeeded]), Some(Succeeded));
}

/// Checking another provider must not recreate the first provider's readiness state.
#[tokio::test]
async fn gateway_oauth_read_retains_each_provider_status() -> Result<()> {
    let home = TempDir::new()?;
    let mut text = String::from("[features]\nsecret_auth_storage = true\n");
    for id in ["first", "second"] {
        text.push_str(&format!(
            r#"
[model_providers.{id}]
name = "{id}"
base_url = "https://{id}.example/v1"
wire_api = "responses"
[model_providers.{id}.gateway_oauth]
authorization_url = "https://{id}.example/authorize"
token_url = "https://{id}.example/token"
client_id = "{id}"
delivery = {{ kind = "header", name = "X-Gateway-Authorization" }}
"#
        ));
    }
    std::fs::write(home.path().join("config.toml"), text)?;
    let config = Arc::new(
        ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .build()
            .await?,
    );
    let auth = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("primary"),
        home.path().to_path_buf(),
    );
    let mut changes = codex_login::subscribe_gateway_auth_status(&auth.runtime_config());
    let (processor, _outgoing) = build_test_processor(config, auth).await;
    for (id, changed) in [("first", true), ("second", true), ("first", false)] {
        let state = processor
            .account_processor
            .gateway_oauth_read(codex_app_server_protocol::GatewayOAuthReadParams {
                model_provider: Some(id.into()),
            })
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
        assert_eq!(state.provider_id, id);
        assert_eq!(state.status, Some(GatewayOAuthStatus::NotReady));
        if changed {
            assert_eq!(
                changes.try_recv()?.status,
                codex_login::GatewayAuthStatus::NotReady
            );
        } else {
            assert!(matches!(
                changes.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
        }
    }
    Ok(())
}
