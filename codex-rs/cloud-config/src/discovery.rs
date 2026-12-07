//! Discovers OAuth endpoints for the config server through RMCP.
//! Explicit OAuth settings take precedence, and discovered settings stay in memory.

use codex_config::ConfigServer;
use codex_config::ConfigServerOAuth;
use codex_config::ConfigServerResolution;
use codex_exec_server::RouteAwareHttpClient;
use codex_login::AuthRouteConfig;
use codex_login::OAuthSessionConfig;
use codex_rmcp_client::discover_authorization_metadata;
use serde::Deserialize;
use std::io;
use std::sync::Arc;
use std::time::Duration;

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn resolve_config_server(
    config: &ConfigServer,
    routes: &AuthRouteConfig,
    previous: Option<&ConfigServerResolution>,
) -> io::Result<ConfigServerResolution> {
    config.validated_base_url().map_err(io::Error::other)?;
    let factory = routes.bootstrap_http_client_factory();
    let outbound_proxy_policy = factory.outbound_proxy_policy();
    let system_proxy_fallback = factory.allows_system_proxy_fallback();
    if let Some(previous) = previous
        && previous.configured == *config
        && previous.outbound_proxy_policy == outbound_proxy_policy
        && previous.system_proxy_fallback == system_proxy_fallback
    {
        previous
            .resolved
            .validated_base_url()
            .map_err(io::Error::other)?;
        return Ok(previous.clone());
    }
    let resolved = ConfigServer {
        base_url: config.base_url.clone(),
        oauth: resolve_oauth(&config.base_url, routes, config.oauth.as_deref())
            .await?
            .map(|oauth| Box::new(ConfigServerOAuth::Explicit(oauth))),
    };
    resolved.validated_base_url().map_err(io::Error::other)?;

    Ok(ConfigServerResolution {
        outbound_proxy_policy,
        system_proxy_fallback,
        configured: config.clone(),
        resolved,
    })
}

async fn resolve_oauth(
    issuer: &str,
    routes: &AuthRouteConfig,
    configured: Option<&ConfigServerOAuth>,
) -> io::Result<Option<OAuthSessionConfig>> {
    let overrides = match configured {
        Some(ConfigServerOAuth::Explicit(session)) => return Ok(Some(session.clone())),
        Some(ConfigServerOAuth::Discover(overrides)) => Some(overrides),
        None => None,
    };
    let client = Arc::new(RouteAwareHttpClient::new(
        routes.bootstrap_http_client_factory().clone(),
    ));
    let metadata = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        discover_authorization_metadata(issuer, client),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "OAuth discovery timed out"))?
    .map_err(|_| io::Error::other("OAuth discovery failed"))?;
    let Some((metadata, resource_scopes)) = metadata else {
        if overrides.is_some() {
            return Err(io::Error::other(
                "OAuth metadata unavailable; publish discovery metadata or set authorization_url and token_url",
            ));
        }
        return Ok(None);
    };
    let overrides = overrides.cloned().unwrap_or_default();
    let client_id = overrides.client_id.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "OAuth discovery requires a client ID. Set gateway.auth.client_id or config_server.oauth.client_id in requirements.toml.",
        )
    })?;
    let device_authorization_url = match overrides.device_authorization_url {
        Some(url) => Some(url),
        None => metadata
            .additional_fields
            .get("device_authorization_endpoint")
            .map(Option::<String>::deserialize)
            .transpose()
            .map_err(|_| io::Error::other("OAuth discovery device endpoint is invalid"))?
            .flatten(),
    };

    Ok(Some(OAuthSessionConfig {
        authorization_url: metadata.authorization_endpoint,
        token_url: metadata.token_endpoint,
        device_authorization_url,
        client_id,
        resource: overrides.resource,
        scopes: overrides.scopes.unwrap_or(resource_scopes),
        redirect_port: overrides.redirect_port,
        credentials_store: Default::default(),
    }))
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
