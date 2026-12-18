#![cfg(test)]

use super::*;
use codex_http_client::NetworkPolicyDenied;
use codex_http_client::OutboundProxyPolicy;
use codex_login::auth::BedrockApiKeyAuth;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::path;

#[test]
fn cached_clients_are_lazy_and_shared_across_auth_modes() {
    let cache =
        RemotePluginClientCache::new(HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault));
    assert!(cache.clients.get().is_none());

    let service = |runtime_auth| {
        RemotePluginServiceConfig::with_cached_clients(
            "https://chatgpt.com/backend-api".to_owned(),
            /*product_sku*/ None,
            runtime_auth,
            &cache,
        )
    };
    let plain = service(None);
    let runtime = service(Some((Default::default(), RuntimeAuthMode::DualHeader)));
    assert!(Arc::ptr_eq(&plain.http_clients, &runtime.http_clients));
}

#[tokio::test]
async fn installed_plugins_reject_bedrock_auth_before_building_a_request() {
    let config = RemotePluginServiceConfig::new(
        "http://localhost".to_owned(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        /*product_sku*/ None,
    );
    let auth = CodexAuth::BedrockApiKey(BedrockApiKeyAuth {
        api_key: "test-key".to_owned(),
        region: "us-east-1".to_owned(),
    });
    assert!(matches!(
        fetch_installed_plugins(
            &config,
            &auth,
            RemoteInstalledPluginScope::All,
            /*include_download_urls*/ true,
            InstalledPluginDisplayAssets::Skip,
        )
        .await,
        Err(RemotePluginCatalogError::UnsupportedAuthMode)
    ));
    assert!(
        config
            .authenticated_request(Method::GET, &config.chatgpt_base_url, &auth)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn inventory_and_signing_keys_reject_cross_origin_redirects() {
    let service = MockServer::start().await;
    let other = MockServer::start().await;
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let config = RemotePluginServiceConfig::new(
        service.uri(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        /*product_sku*/ None,
    );
    for endpoint in ["/ps/plugins/installed", "/ps/plugins/signing-keys"] {
        Mock::given(path(endpoint))
            .and(header("chatgpt-account-id", "account_id"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/next"))
            .expect(1)
            .mount(&service)
            .await;
    }
    Mock::given(path("/next"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", other.uri()))
        .expect(2)
        .mount(&service)
        .await;

    let inventory = fetch_installed_plugins(
        &config,
        &auth,
        RemoteInstalledPluginScope::All,
        /*include_download_urls*/ true,
        InstalledPluginDisplayAssets::Skip,
    )
    .await;
    assert!(matches!(
        inventory,
        Err(RemotePluginCatalogError::Request {
            source: RouteAwareRequestError::Policy(NetworkPolicyDenied::Destination),
            ..
        })
    ));
    let url = format!("{}/ps/plugins/signing-keys", service.uri());
    let (request, headers) = prepare_signing_key_request(&config, url, Some(&auth))
        .await
        .unwrap();
    assert!(matches!(
        request.headers(headers).send().await,
        Err(RouteAwareRequestError::Policy(
            NetworkPolicyDenied::Destination
        ))
    ));
    assert!(other.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn plugin_credentials_are_scoped_to_the_configured_service_origin() {
    let config = RemotePluginServiceConfig::new(
        "https://plugins.example/backend-api".into(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        /*product_sku*/ None,
    );
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    // The URL parser normalizes the host and default HTTPS port.
    assert!(
        config
            .authenticated_request(
                Method::GET,
                "https://PLUGINS.example:443/ps/plugins/installed",
                &auth
            )
            .await
            .is_ok()
    );
    for url in [
        "https://plugins.example.evil.test/?sig=secret",
        "https://plugins.example@evil.test/",
        "https://plugins.example:8443/",
        "http://plugins.example/",
        "/ps/plugins/installed",
    ] {
        let Err(err) = config.authenticated_request(Method::GET, url, &auth).await else {
            panic!("unexpected authenticated request");
        };
        assert!(!err.to_string().contains("secret"));
    }
}
