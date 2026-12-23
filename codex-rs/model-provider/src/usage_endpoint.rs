//! Fetch usage with the configured provider authentication, without interactive login or redirects.

use crate::ResolvedProviderAuth;
use crate::auth::resolve_provider_auth;
use crate::combined_auth::compose_auth;
use crate::create_model_provider;
use crate::provider_uses_first_party_auth_path;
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
use codex_model_provider_info::GatewayOAuthConfig;
use codex_model_provider_info::ModelProviderInfo;
use std::sync::Arc;
use std::time::Duration;

const USAGE_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 5);

/// Read usage using only the configured provider's credentials.
/// Returns `Ok(None)` only when the usage endpoint responds with HTTP 404.
pub async fn read_provider_usage(
    info: &ModelProviderInfo,
    owner: Arc<AuthManager>,
    factory: HttpClientFactory,
) -> Result<Option<CurrentUserSpend>, String> {
    info.validate()?;
    let url = info
        .usage_url
        .as_deref()
        .ok_or("missing usage_url")?
        .clone();
    // With named sign-ins, the gateway needs only `gateway_sso` to report usage.
    // Keep tokens for ChatGPT and other gateways out of this request.
    let usage_provider = if let Some(GatewayOAuthConfig::Named(sign_ins)) = &info.gateway_oauth {
        let mut sso = sign_ins[GatewayOAuthConfig::GATEWAY_SSO].clone();
        sso.openai_delivery = None;
        ModelProviderInfo {
            name: info.name.clone(),
            base_url: info.base_url.clone(),
            query_params: info.query_params.clone(),
            gateway_oauth: Some(GatewayOAuthConfig::OAuth(sso)),
            ..Default::default()
        }
    } else {
        info.clone()
    };
    tokio::time::timeout(USAGE_TIMEOUT, async {
        let provider = create_model_provider(usage_provider, Some(Arc::clone(&owner)));
        let info = provider.info();
        let manager = provider
            .gateway_auth_manager()
            .map_err(|_| "Could not initialize gateway authentication")?
            .map(|manager| Ok(manager.without_interactive_login()));
        let (resolved, factory) = if provider_uses_first_party_auth_path(info) {
            // Let a rotating login finish saving even if the usage read times out.
            let (credential, captured) =
                tokio::spawn(async move { owner.auth_with_http_client_factory().await })
                    .await
                    .map_err(|_| "Could not resolve provider credentials for usage")?
                    .ok_or("Sign in to your primary account to read gateway usage")?;
            // Keep the thread's transport settings, bound to the login selected before gateway OAuth.
            let policy = factory
                .network_policy()
                .clone()
                .with_account_binding(captured.network_policy())
                .ok_or("Could not initialize the gateway usage client")?;
            let auth = resolve_provider_auth(Some(&credential), info)
                .map_err(|_| "Could not resolve provider credentials for usage")?;
            let mut resolved = ResolvedProviderAuth::new(auth);
            resolved.credential = Some(credential);
            (resolved, factory.with_network_policy(policy))
        } else {
            let primary = if info.has_command_auth() {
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
            (resolved, factory)
        };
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
        match codex_api::get_current_user_usage(transport, api_provider, resolved.auth, request_url)
            .await
        {
            Ok(spend) => Ok(Some(spend)),
            Err(ApiError::Transport(TransportError::Http {
                status: http::StatusCode::NOT_FOUND,
                ..
            })) => Ok(None),
            Err(ApiError::Transport(TransportError::Http { status, .. })) => Err(format!(
                "Gateway usage request failed (HTTP {})",
                status.as_u16()
            )),
            Err(ApiError::InvalidRequest { .. }) => {
                Err("Invalid monthly usage response from the gateway".into())
            }
            Err(_) => Err("Could not fetch gateway usage".into()),
        }
    })
    .await
    .map_err(|_| "Gateway usage request timed out".to_string())?
}
