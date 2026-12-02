//! Fetch usage with provider-owned credentials, without interactive login or redirects.

use crate::combined_auth::compose_auth;
use crate::create_model_provider;
use crate::request_setup::resolve_request_auth;
use crate::resolve_api_provider;
use codex_api::ApiError;
use codex_api::CurrentUserSpend;
use codex_api::ReqwestTransport;
use codex_api::TransportError;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_login::default_client::ClientRedirectPolicy;
use codex_login::default_client::create_client_for_route_async;
use codex_model_provider_info::ModelProviderInfo;
use std::sync::Arc;
use std::time::Duration;

const USAGE_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 5);

/// Read usage using only the configured provider's credentials.
pub async fn read_provider_usage(
    info: &ModelProviderInfo,
    owner: Arc<AuthManager>,
    factory: HttpClientFactory,
) -> Result<CurrentUserSpend, String> {
    info.validate()?;
    let url = info
        .usage_url
        .as_deref()
        .ok_or("missing usage_url")?
        .clone();
    tokio::time::timeout(USAGE_TIMEOUT, async {
        let provider = create_model_provider(info.clone(), Some(owner));
        let manager = provider
            .gateway_auth_manager()
            .map_err(|_| "Could not initialize gateway authentication")?
            .map(|manager| Ok(manager.without_interactive_login()));
        // Only command auth has its own manager. Otherwise this would read ChatGPT credentials.
        let primary = if info.auth.is_some() {
            provider.auth_manager()
        } else {
            None
        };
        let resolved = resolve_request_auth(
            info.clone(),
            primary,
            /*runtime*/ None,
            /*scope*/ None,
            Some(url.clone()),
        )
        .await
        .map_err(|_| "Could not resolve provider credentials for usage")?;
        let api_provider = resolve_api_provider(info, resolved.credential.as_ref())
            .map_err(|_| "Could not resolve the usage provider")?;
        let mut request_url = codex_http_client::validate_endpoint_url(&url, "usage_url")?;
        if let Some(params) = &api_provider.query_params
            && !params.is_empty()
        {
            request_url.query_pairs_mut().extend_pairs(params);
        }
        let request_url = request_url.to_string();
        let resolved = compose_auth(info, manager.as_ref(), resolved)
            .await
            .map_err(
                |_| "Gateway credentials unavailable. Sign in to the gateway and try again.",
            )?;
        let client = create_client_for_route_async(
            factory,
            request_url.clone(),
            ClientRouteClass::Api,
            ClientRedirectPolicy::Reject,
        )
        .await
        .map_err(|_| "Could not initialize the gateway usage client")?;
        let transport = ReqwestTransport::from_http_client(client.without_request_logging());
        // URLs and gateway error bodies can contain secrets.
        codex_api::get_current_user_usage(transport, api_provider, resolved.auth, request_url)
            .await
            .map_err(|error| match error {
                ApiError::Transport(TransportError::Http { status, .. }) => {
                    format!("Gateway usage request failed (HTTP {})", status.as_u16())
                }
                ApiError::InvalidRequest { .. } => {
                    "Invalid monthly usage response from the gateway".into()
                }
                _ => "Could not fetch gateway usage".into(),
            })
    })
    .await
    .map_err(|_| "Gateway usage request timed out".to_string())?
}
