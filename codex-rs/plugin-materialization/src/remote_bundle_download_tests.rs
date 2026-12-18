#![cfg(test)]

use super::*;
use crate::remote::RemotePluginClientCache;
use codex_features::RuntimeAuthMode;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;

#[test]
fn rejects_oversized_remote_id_before_download() {
    let id = "x".repeat(MAX_REMOTE_PLUGIN_ID_BYTES + 1);
    let err = validate_remote_plugin_bundle(
        &id,
        "openai-curated-remote",
        RemotePluginScope::Global,
        "linear",
        Some("1.2.3"),
        &RemotePluginArchiveDownload::new(Some("https://example.com/linear.tar.gz".to_string())),
        /*app_manifest*/ None,
    )
    .expect_err("oversized id should be rejected before download");
    assert!(matches!(
        err,
        RemotePluginBundleInstallError::Store(PluginStoreError::Invalid(_))
    ));
}

#[tokio::test]
#[tracing_test::traced_test]
async fn bundle_download_omits_credentials_and_does_not_log_the_signed_url() {
    tracing::debug!(target: "codex_http_client", "download log capture enabled");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/signed/plugin-bundle"))
        .and(query_param("sig", "signed-token"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bundle"))
        .expect(1)
        .mount(&server)
        .await;
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let config = RemotePluginServiceConfig::new(
        format!("{}/backend-api", server.uri()),
        factory,
        /*product_sku*/ None,
    );
    let download_url = format!("{}/signed/plugin-bundle?sig=signed-token", server.uri());

    let err =
        download_remote_plugin_bundle_with_limit(&config, &download_url, /*max_bytes*/ 64)
            .await
            .expect_err("plain HTTP final URL should remain unsupported");

    assert!(matches!(
        err,
        RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl { .. }
    ));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    for name in [
        "authorization",
        "chatgpt-account-id",
        "x-openai-agent-assertion",
    ] {
        assert!(!requests[0].headers.contains_key(name));
    }
    assert!(logs_contain("download log capture enabled"));
    assert!(!logs_contain("signed-token"));
    assert!(!err.to_string().contains("signed-token"));
    assert!(!format!("{err:?}").contains("signed-token"));
}

#[tokio::test]
async fn runtime_bundle_download_follows_redirect_without_actor_auth() {
    let origin = MockServer::start().await;
    let destination = MockServer::start().await;
    let final_url = format!("{}/bundle", destination.uri());
    Mock::given(path("/bundle"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", &final_url))
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(path("/bundle"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bundle"))
        .expect(1)
        .mount(&destination)
        .await;
    let config = RemotePluginServiceConfig::with_cached_clients(
        origin.uri(),
        /*product_sku*/ None,
        Some((Default::default(), RuntimeAuthMode::AssertionOnly)),
        &RemotePluginClientCache::new(HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)),
    );
    let error = download_remote_plugin_bundle_with_limit(
        &config,
        &format!("{}/bundle", origin.uri()),
        /*max_bytes*/ 64,
    )
    .await
    .expect_err("HTTP final URLs remain unsupported after following redirects");
    assert!(
        matches!(
            &error,
            RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl { .. }
        ),
        "expected rejection of the HTTP redirect destination: {error}"
    );
    let mut requests = origin.received_requests().await.unwrap();
    requests.extend(destination.received_requests().await.unwrap());
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(!request.headers.contains_key("authorization"));
        assert!(!request.headers.contains_key("chatgpt-account-id"));
        assert!(!request.headers.contains_key("x-openai-agent-assertion"));
    }
}
