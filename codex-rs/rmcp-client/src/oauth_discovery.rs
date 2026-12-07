//! Resolves published OAuth metadata through RMCP and Codex's existing HTTP adapter.
//! The caller supplies network policy and an overall discovery deadline.

use std::sync::Arc;

use anyhow::Result;
use codex_exec_server::HttpClient;
use http::HeaderMap;
use rmcp::transport::AuthorizationManager;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationMetadata;

use crate::http_client_adapter::StreamableHttpRedirectMode;
use crate::oauth_http_client::OAuthHttpClientAdapter;
use crate::www_authenticate::valid_scope_token;

/// Returns the published authorization endpoints and the protected resource's
/// login scopes. The issuer's scope catalog is independent of this resource.
///
/// Returns `Ok(None)` when RMCP finds no usable document, for example when a
/// direct issuer publishes only device and token endpoints. Discards synthesized
/// legacy endpoints and propagates discovery errors.
pub async fn discover_authorization_metadata(
    url: &str,
    http_client: Arc<dyn HttpClient>,
) -> Result<Option<(AuthorizationMetadata, Vec<String>)>> {
    let client = OAuthHttpClientAdapter::new_with_redirect_mode(
        http_client,
        HeaderMap::new(),
        url,
        /*has_configured_headers*/ false,
        StreamableHttpRedirectMode::Legacy,
    )?;
    let manager = AuthorizationManager::new_with_oauth_http_client(url, Arc::new(client)).await?;
    // Seed a scope-free initial challenge so RMCP still follows metadata pointers
    // but ignores scope hints from the base URL, which may serve a different API.
    match manager
        .resolve_metadata_from_challenge(Some("Bearer"))
        .await
    {
        Ok(resolution) if !resolution.source.is_discovered() => Ok(None),
        Ok(resolution) => {
            // Leave issuer metadata unset so RMCP cannot append offline_access.
            let mut scopes = manager.select_initial_scopes(&[]).await;
            scopes.retain(|scope| valid_scope_token(scope));
            Ok(Some((resolution.metadata, scopes)))
        }
        Err(AuthError::NoAuthorizationSupport) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[path = "oauth_discovery_tests.rs"]
mod tests;
