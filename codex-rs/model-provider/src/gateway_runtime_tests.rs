//! Gateway authentication and logout across HTTP and WebSocket clients.
#![cfg(test)]

use super::*;
use base64::Engine;
use codex_api::ApiError;
use codex_api::Compression;
use codex_api::ResponsesClient;
use codex_api::TransportError;
use codex_http_client::DestinationPolicy;
use codex_http_client::HttpClientFactory;
use codex_http_client::NetworkPolicyController;
use codex_http_client::OutboundProxyPolicy;
use codex_login::CodexAuth;
use codex_model_provider_info::GatewayOAuthConfig;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_model_provider_info::GatewayOAuthSettings;
use codex_model_provider_info::OAuthCredentialsStore;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::openai_models::ModelsResponse;
use codex_runtime_agent_instance::AgentHostAuthorization;
use codex_runtime_agent_instance::RuntimeRegistrationMetadata;
use codex_runtime_agent_instance::RuntimeRole;
use http::HeaderMap;
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

fn gateway_info(base: &str, catalog: &str) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "Custom gateway".into(),
        model_catalog_url: Some(catalog.to_string().into()),
        env_http_headers: None,
        gateway_oauth: Some(GatewayOAuthConfig::OAuth(GatewayOAuthSettings {
            authorization_url: "https://login.example.test/authorize".into(),
            device_authorization_url: None,
            token_url: "https://login.example.test/token".into(),
            client_id: "test-client".into(),
            resource: None,
            scopes: Vec::new(),
            redirect_port: None,
            credentials_store: OAuthCredentialsStore::File,
            openai_delivery: None,
            delivery: GatewayOAuthDelivery::Header {
                name: "x-gateway-auth".into(),
                scheme: "Bearer".into(),
            },
        })),
        ..ModelProviderInfo::create_openai_provider(Some(base.into()))
    }
}

fn runtime(server: &MockServer, credentials: &Arc<AuthManager>) -> Arc<RuntimeAuthManager> {
    Arc::new(RuntimeAuthManager::new(
        Arc::clone(credentials),
        AgentHostAuthorization::InstallationId {
            installation_id: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
        },
        RuntimeRegistrationMetadata {
            harness: None,
            harness_version: None,
            role: RuntimeRole::Orchestrator,
        },
        format!("{}/agent/register", server.uri()).parse().unwrap(),
    ))
}

#[tokio::test]
async fn usage_rejects_a_login_revoked_during_gateway_refresh() {
    let server = MockServer::start().await;
    let base = server.uri();
    let mut info = gateway_info(&base, &format!("{base}/models"));
    info.usage_url = Some(format!("{base}/usage").into());
    let Some(GatewayOAuthConfig::OAuth(oauth)) = &mut info.gateway_oauth else {
        unreachable!()
    };
    oauth.token_url = format!("{base}/token");
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "access_token": "refreshed", "expires_in": 3600
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let controller = NetworkPolicyController::default();
    let policy = controller.policy();
    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
        .with_network_policy(policy.clone());
    let owner = AuthManager::from_api_key(
        "primary-key",
        codex_login::AuthRuntimeConfig {
            codex_home: home.path().to_path_buf(),
            auth_route_config: codex_login::AuthRouteConfig::from_http_client_factory(
                factory.clone(),
            ),
        },
    );
    let _gateway = crate::test_support::seed_gateway_auth(
        &info,
        &owner,
        json!({"access_token": "expired", "refresh_token": "refresh", "expires_at": 0}),
    );
    let mut events = codex_login::subscribe_gateway_auth_status(&owner.runtime_config());
    let usage = crate::read_provider_usage(&info, owner, factory);
    tokio::pin!(usage);
    // The refresh task publishes success before returning the token to the usage read.
    let event = tokio::select! {
        biased;
        event = events.recv() => event.unwrap(),
        _ = &mut usage => panic!("usage finished before gateway refresh"),
    };
    assert_eq!(event.status, codex_login::GatewayAuthStatus::Succeeded);

    // Simulate an account switch where the new account also permits this destination.
    policy.invalidate();
    assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
    assert!(usage.await.is_err());
    // Only the refresh request reached the gateway.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn logout_blocks_http_retry_and_handshake_headers() {
    let server = MockServer::start().await;
    let first_post = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&first_post);
    Mock::given(header("x-gateway-auth", "Bearer gateway-token"))
        .and(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            ResponseTemplate::new(StatusCode::SERVICE_UNAVAILABLE)
        })
        .expect(1)
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let owner = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("primary-key"),
        home.path().to_path_buf(),
    );
    let info = gateway_info(&server.uri(), &format!("{}/models", server.uri()));
    let gateway = crate::test_support::seed_gateway_auth(
        &info,
        &owner,
        json!({"access_token": "gateway-token", "expires_at": i64::MAX}),
    );
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let provider = ConfiguredModelProvider::new(info, Some(owner), /*runtime_auth*/ None);
    let queued = crate::request_auth_owner(&provider).unwrap();
    let prepared = crate::resolve_request(
        &provider, /*scope*/ None, /*routing*/ None, factory,
    )
    .await
    .unwrap();
    assert_eq!(prepared.auth_owner.as_ref(), Some(&queued));
    assert!(queued.is_current());

    // Realtime reconnects reuse the auth provider to prepare handshake headers.
    let auth = Arc::clone(&prepared.api_auth);
    let handshake = || auth.apply_auth_headers(HeaderMap::new());
    assert_eq!(
        handshake().await.unwrap()["x-gateway-auth"],
        "Bearer gateway-token"
    );

    let responses = ResponsesClient::new(
        prepared.http_transport("responses").unwrap(),
        prepared.api_provider,
        prepared.api_auth,
    );
    let stream = responses.stream(
        json!({"model": "test", "input": []}),
        HeaderMap::new(),
        Compression::None,
        /*turn_state*/ None,
    );
    tokio::pin!(stream);
    // Stop polling the client after dispatch so logout completes before its automatic retry.
    tokio::select! {
        biased;
        () = first_post.notified() => {},
        _ = &mut stream => panic!("Responses request ended before reaching the gateway"),
    }
    assert!(gateway.logout().await.unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 2), queued.changed())
        .await
        .unwrap();
    assert!(!queued.is_current());
    assert_ne!(Some(queued), crate::request_auth_owner(&provider));

    assert!(matches!(
        stream.await,
        Err(ApiError::Transport(TransportError::Build(_)))
    ));
    assert!(matches!(
        handshake().await,
        Err(codex_api::AuthError::Build(_))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

fn chained_gateway_info() -> ModelProviderInfo {
    let mut info = gateway_info(
        "https://gateway.example.test",
        "https://gateway.example.test/models",
    );
    let Some(GatewayOAuthConfig::OAuth(company)) = info.gateway_oauth.take() else {
        unreachable!()
    };
    let inference = GatewayOAuthSettings {
        client_id: "inference".into(),
        delivery: GatewayOAuthDelivery::default(),
        ..company.clone()
    };
    info.requires_openai_auth = false;
    info.gateway_oauth = Some(GatewayOAuthConfig::Named(
        [
            ("gateway_sso".into(), company),
            ("inference".into(), inference),
        ]
        .into(),
    ));
    info
}

#[tokio::test]
async fn upstream_logout_invalidates_queued_work_without_changing_the_primary_account() {
    let home = tempfile::tempdir().unwrap();
    let primary = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("unchanged"),
        home.path().to_path_buf(),
    );
    let info = chained_gateway_info();
    let Some(GatewayOAuthConfig::Named(sign_ins)) = &info.gateway_oauth else {
        unreachable!()
    };
    let seed = |name: &str, id: &str| {
        crate::shared_state::test_support::seed_gateway_sign_in(
            sign_ins[name].clone(),
            &primary,
            json!({"authorization_id": id, "access_token": id, "expires_at": i64::MAX}),
        )
    };
    let _company = seed("gateway_sso", "company");
    let _live = seed("inference", "first");
    let provider = ConfiguredModelProvider::new(
        info.clone(),
        Some(primary.clone()),
        /*runtime_auth*/ None,
    );
    let resolve = || {
        crate::resolve_request(
            &provider,
            /*scope*/ None,
            /*routing*/ None,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        )
    };
    let account = primary.auth_owner();
    let queued = crate::request_auth_owner(&provider).unwrap();
    let prepared = resolve().await.unwrap();
    assert_eq!(prepared.auth_owner.as_ref(), Some(&queued));
    let headers = || prepared.api_auth.apply_auth_headers(HeaderMap::new());
    assert_eq!(headers().await.unwrap()["authorization"], "Bearer first");

    let peer = seed("inference", "first");
    assert!(peer.logout().await.unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 2), queued.changed())
        .await
        .unwrap();
    assert!(headers().await.is_err());
    let _replacement = seed("inference", "second");
    // A late result can arrive before this client has resolved another request.
    assert!(!queued.is_current());
    let current = resolve().await.unwrap().auth_owner.unwrap();
    assert_ne!(queued, current);
    assert!(current.is_current());
    assert_eq!(primary.auth_owner(), account);
}

#[tokio::test]
async fn dual_header_gateway_keeps_primary_and_gateway_auth_without_registration() {
    gateway_keeps_primary_and_gateway_auth_without_registration(RuntimeAuthMode::DualHeader).await;
}

#[tokio::test]
async fn assertion_only_gateway_keeps_primary_and_gateway_auth_without_registration() {
    gateway_keeps_primary_and_gateway_auth_without_registration(RuntimeAuthMode::AssertionOnly)
        .await;
}

async fn gateway_keeps_primary_and_gateway_auth_without_registration(mode: RuntimeAuthMode) {
    let claims = json!({"session_id":"session-a","https://api.openai.com/auth":{"user_id":"user-a","chatgpt_account_id":"workspace-a"}});
    let access_token = format!(
        "e30.{}.signature",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    for primary in [
        CodexAuth::from_api_key("test-api-key"),
        CodexAuth::from_external_chatgpt_tokens(
            &access_token,
            "workspace-a",
            /*chatgpt_plan_type*/ None,
        )
        .unwrap(),
    ] {
        let server = MockServer::start().await;
        let home = tempfile::tempdir().unwrap();
        let expected_primary = if primary.is_api_key_auth() {
            "Bearer test-api-key".to_owned()
        } else {
            format!("Bearer {access_token}")
        };
        let credentials =
            AuthManager::from_auth_for_testing_with_home(primary, home.path().to_path_buf());
        let info = gateway_info(
            "https://gateway.internal.api.openai.org/v1",
            "https://gateway.internal.api.openai.org/v1/models?format=codex",
        );
        crate::test_support::seed_gateway_auth(
            &info,
            &credentials,
            json!({"access_token":"gateway-token","refresh_token":"gateway-refresh","expires_at":i64::MAX}),
        );
        let mut provider = ConfiguredModelProvider::new(
            info.clone(),
            Some(Arc::clone(&credentials)),
            Some((runtime(&server, &credentials), mode)),
        );
        let mut prepared = crate::resolve_request(
            &provider,
            /*scope*/ None,
            /*routing*/ None,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        )
        .await
        .unwrap();
        assert_eq!(prepared.runtime_id, None);
        let inference_headers = prepared
            .api_auth
            .apply_auth_headers(prepared.api_provider.headers.clone())
            .await
            .unwrap();
        assert_eq!(inference_headers["authorization"], expected_primary);
        assert_eq!(inference_headers["x-gateway-auth"], "Bearer gateway-token");
        assert!(!inference_headers.contains_key("x-openai-agent-assertion"));

        let model = model_info_from_slug("gateway-sentinel-model");
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ModelsResponse {
                models: vec![model.clone()],
            }))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\"}}\n\n",
                    ),
            )
            .expect(1)
            .mount(&server)
            .await;
        // Eligibility was selected from the real HTTPS gateway URLs. Substitute only
        // transport destinations so production catalog/Responses clients reach the fixture.
        provider.info.base_url = Some(server.uri());
        provider.info.model_catalog_url = Some(format!("{}/models", server.uri()).into());
        let models = provider.models_manager_without_cache(/*config_model_catalog*/ None);
        models.set_api_key_model_discovery_enabled(/*enabled*/ true);
        let catalog = models
            .raw_model_catalog(
                RefreshStrategy::Online,
                HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            )
            .await;
        assert_eq!(
            catalog
                .models
                .iter()
                .find(|candidate| candidate.slug == model.slug),
            Some(&model)
        );

        prepared.api_provider.base_url = server.uri();
        let transport = prepared.http_transport("responses").unwrap();
        let client = ResponsesClient::new(transport, prepared.api_provider, prepared.api_auth);
        let _stream = client
            .stream(
                json!({"model": "test", "input": []}),
                http::HeaderMap::new(),
                Compression::None,
                /*turn_state*/ None,
            )
            .await
            .unwrap();
        server.verify().await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(request.headers["authorization"], expected_primary);
            assert_eq!(request.headers["x-gateway-auth"], "Bearer gateway-token");
            assert!(!request.headers.contains_key("x-openai-agent-assertion"));
            assert_ne!(request.url.path(), "/agent/register");
        }
    }
}

#[tokio::test]
async fn gateway_runtime_eligibility_is_destination_specific_and_fail_closed() {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    let credentials = AuthManager::from_auth_for_testing_with_home(
        CodexAuth::from_api_key("test-api-key"),
        home.path().to_path_buf(),
    );
    let runtime = runtime(&server, &credentials);
    let gateway = "https://gateway.internal.api.openai.org/v1";
    let supported = "https://api.openai.com/v1";
    for mode in [RuntimeAuthMode::DualHeader, RuntimeAuthMode::AssertionOnly] {
        for (base, catalog, expected) in [
            (gateway, gateway, (None, None)),
            (gateway, supported, (None, Some(mode))),
            (supported, gateway, (Some(mode), None)),
            (supported, supported, (Some(mode), Some(mode))),
        ] {
            let provider = ConfiguredModelProvider::new(
                gateway_info(base, catalog),
                Some(Arc::clone(&credentials)),
                Some((Arc::clone(&runtime), mode)),
            );
            assert_eq!(
                (
                    provider.runtime_auth.as_ref().map(|(_, mode)| *mode),
                    provider
                        .catalog_runtime_auth
                        .as_ref()
                        .map(|(_, mode)| *mode),
                ),
                expected
            );
        }
        for destination in [
            "http://api.openai.com/v1",
            "https://api.openai.com:8443/v1",
            "https://user@api.openai.com/v1",
            "https://api.openai.com../v1",
            "https://gateway.internal.api.openai.org:8443/v1",
            "https://gateway.internal.api.openai.org/v1#fragment",
        ] {
            let provider = ConfiguredModelProvider::new(
                gateway_info(destination, destination),
                Some(Arc::clone(&credentials)),
                Some((Arc::clone(&runtime), mode)),
            );
            assert!(provider.runtime_auth.is_some(), "{mode:?} {destination}");
            assert!(
                provider.request_auth(/*scope*/ None).await.is_err(),
                "{mode:?} {destination}"
            );
        }
        let mut without_gateway_auth = gateway_info(gateway, gateway);
        without_gateway_auth.gateway_oauth = None;
        let provider = ConfiguredModelProvider::new(
            without_gateway_auth,
            Some(Arc::clone(&credentials)),
            Some((Arc::clone(&runtime), mode)),
        );
        assert!(
            provider
                .request_auth(/*scope*/ None)
                .await
                .err()
                .expect("unsupported destination must fail")
                .to_string()
                .contains("runtime auth does not support this OpenAI endpoint"),
            "{mode:?}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
