//! Resolves gateway credentials and pairs each token with its configured delivery.

use std::sync::Arc;

use crate::ProviderUnauthorizedRecovery;
use crate::gateway_export::GatewayExport;
use codex_login::AuthManager;
use codex_login::AuthRuntimeConfig;
use codex_login::GatewayAuthError;
use codex_login::OAuthSessionBinding;
use codex_login::OAuthSessionManager;
use codex_model_provider_info::GatewayOAuthConfig;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_model_provider_info::GatewayOAuthSettings;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use http::HeaderName;
use http::HeaderValue;

/// Resolves the credentials needed for a provider before sending a request.
#[derive(Debug)]
pub struct GatewayAuthManager {
    source: GatewayCredentialSource,
    allow_interactive_login: bool,
}

#[derive(Debug, Clone)]
enum GatewayCredentialSource {
    Export(Arc<GatewayExport>, GatewayOAuthDelivery),
    OAuth(Vec<GatewaySignIn>),
}

#[derive(Debug, Clone)]
struct GatewaySignIn {
    session: Arc<OAuthSessionManager>,
    // Two named entries can send the same grant in different headers.
    // Keep one session so we only prompt and refresh once.
    deliveries: Vec<GatewayOAuthDelivery>,
}

/// Keep each request bound to the sessions that supplied its credentials.
pub(crate) struct GatewayHeaders {
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    pub(crate) bindings: Arc<[OAuthSessionBinding]>,
}

impl GatewayHeaders {
    pub(crate) fn check_sessions(&self) -> std::result::Result<(), String> {
        if self.bindings.iter().any(|binding| !binding.is_current()) {
            return Err("Gateway sign-in changed. Please retry the request.".into());
        }
        Ok(())
    }
}

impl GatewayAuthManager {
    /// Share the inference session and credential store with another gateway client.
    pub fn shared_oauth_session(
        settings: &GatewayOAuthSettings,
        runtime: &AuthRuntimeConfig,
    ) -> std::io::Result<Arc<OAuthSessionManager>> {
        crate::shared_state::process_shared_state().gateway_oauth_session(settings, runtime)
    }

    pub(crate) fn new(
        provider: &ModelProviderInfo,
        config: &GatewayOAuthConfig,
        owner: &Arc<AuthManager>,
    ) -> std::result::Result<Self, String> {
        let state = crate::shared_state::process_shared_state();
        let source = match config {
            GatewayOAuthConfig::Export {
                credential_export,
                delivery,
                ..
            } => GatewayCredentialSource::Export(
                state.gateway_export(provider, credential_export, owner),
                delivery.clone(),
            ),
            GatewayOAuthConfig::OAuth(_) | GatewayOAuthConfig::Named(_) => {
                let runtime = owner.runtime_config();
                let mut sign_ins = Vec::new();
                // Prompt for the gateway's own sign-in first, then the others in name order.
                if let Some(sso) = config.gateway_sso() {
                    add_sign_in(&mut sign_ins, sso, &runtime)?;
                }
                if let GatewayOAuthConfig::Named(entries) = config {
                    for (name, settings) in entries {
                        if name != GatewayOAuthConfig::GATEWAY_SSO {
                            add_sign_in(&mut sign_ins, settings, &runtime)?;
                        }
                    }
                }
                GatewayCredentialSource::OAuth(sign_ins)
            }
        };
        Ok(Self {
            source,
            allow_interactive_login: true,
        })
    }

    pub(crate) async fn prepare_retry(&self) -> ProviderUnauthorizedRecovery {
        match &self.source {
            GatewayCredentialSource::Export(export, _) => {
                export.invalidate().await;
                ProviderUnauthorizedRecovery::Recovered
            }
            GatewayCredentialSource::OAuth(_) => ProviderUnauthorizedRecovery::NotConfigured,
        }
    }

    /// Interactive sessions required for this provider. Exporters have no sign-in.
    pub fn oauth_sessions(&self) -> impl Iterator<Item = &Arc<OAuthSessionManager>> {
        let credentials = match &self.source {
            GatewayCredentialSource::OAuth(credentials) => credentials.as_slice(),
            GatewayCredentialSource::Export(..) => &[],
        };
        credentials.iter().map(|sign_in| &sign_in.session)
    }

    pub(crate) fn without_interactive_login(&self) -> Arc<Self> {
        // The catalog can't open a browser, but it still needs to see sign-ins
        // completed elsewhere. Keep sharing the same sessions with inference.
        Arc::new(Self {
            source: self.source.clone(),
            allow_interactive_login: false,
        })
    }

    /// Check credentials even when a cached catalog avoids the network request.
    pub async fn ensure_authenticated(&self) -> Result<()> {
        self.resolve_headers().await.map(drop)
    }

    pub(crate) async fn resolve_headers(&self) -> Result<GatewayHeaders> {
        let mut headers = Vec::new();
        let mut bindings = Vec::new();
        match &self.source {
            GatewayCredentialSource::Export(export, delivery) => {
                let token = export.token().await?;
                headers.push(delivery.header(&token).map_err(CodexErr::InvalidRequest)?);
            }
            GatewayCredentialSource::OAuth(credentials) => {
                for sign_in in credentials {
                    let mut session = sign_in.session.as_ref().clone();
                    if !self.allow_interactive_login {
                        session = session.without_interactive_login();
                    }
                    let (token, binding) = session
                        .resolve_bound_access_token()
                        .await
                        .map_err(gateway_auth_error)?;
                    bindings.push(binding);
                    for delivery in &sign_in.deliveries {
                        headers.push(delivery.header(&token).map_err(CodexErr::InvalidRequest)?);
                    }
                }
            }
        }
        let resolved = GatewayHeaders {
            headers,
            bindings: bindings.into(),
        };
        // An earlier sign-in can change while we refresh a later one. A cached
        // model list can skip the check at send time, so check here too.
        resolved
            .check_sessions()
            .map_err(CodexErr::InvalidRequest)?;
        Ok(resolved)
    }
}

// One saved sign-in can supply several headers. Prompt and refresh once per grant.
fn add_sign_in(
    sign_ins: &mut Vec<GatewaySignIn>,
    settings: &GatewayOAuthSettings,
    runtime: &AuthRuntimeConfig,
) -> std::result::Result<(), String> {
    let session = GatewayAuthManager::shared_oauth_session(settings, runtime)
        .map_err(|_| "failed to create provider OAuth HTTP client".to_string())?;
    if let Some(existing) = sign_ins
        .iter_mut()
        .find(|sign_in| sign_in.session.shares_credentials_with(session.config()))
    {
        // The storage key omits the redirect port and device URL. Two different
        // login flows would overwrite each other's saved token.
        if existing.session.config() != session.config() {
            return Err("Sign-ins sharing a credential must use the same redirect_port and device_authorization_url".into());
        }
        existing.deliveries.push(settings.delivery.clone());
    } else {
        sign_ins.push(GatewaySignIn {
            session,
            deliveries: vec![settings.delivery.clone()],
        });
    }
    Ok(())
}

fn gateway_auth_error(error: std::io::Error) -> CodexErr {
    if let Some(login_error) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<GatewayAuthError>())
    {
        return match login_error {
            GatewayAuthError::LoginRequired | GatewayAuthError::DeviceLoginRequired => {
                CodexErrorDetails::GatewayLoginRequired(login_error.to_string()).into()
            }
            GatewayAuthError::LoginInProgress => CodexErr::InvalidRequest(login_error.to_string()),
        };
    }
    // Issuer errors may echo arbitrary credentials from configured URLs. Keep the
    // diagnostic safe and bounded, preserving retries for transient failures.
    CodexErr::Io(std::io::Error::new(
        error.kind(),
        "Gateway OAuth authentication failed; check the gateway configuration and credential store.",
    ))
}
