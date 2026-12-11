#![cfg(test)]

use super::*;
use codex_http_client::OutboundProxyPolicy;
use codex_login::auth::BedrockApiKeyAuth;

#[test]
fn cached_clients_are_lazy_and_separate_runtime_auth() {
    let cache =
        RemotePluginClientCache::new(HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault));
    let service = |runtime_auth| {
        RemotePluginServiceConfig::with_cached_clients(
            "https://chatgpt.com/backend-api".to_owned(),
            /*product_sku*/ None,
            runtime_auth,
            &cache,
        )
    };
    assert!(cache.plain.get().is_none());
    let plain = service(None);
    assert!(cache.runtime.get().is_none());
    let runtime = service(Some((Default::default(), RuntimeAuthMode::DualHeader)));
    assert!(!Arc::ptr_eq(&plain.http_clients, &runtime.http_clients));
    assert!(Arc::ptr_eq(
        &plain.http_clients,
        &service(None).http_clients
    ));
    let assertion = service(Some((Default::default(), RuntimeAuthMode::AssertionOnly)));
    assert!(Arc::ptr_eq(&runtime.http_clients, &assertion.http_clients));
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
