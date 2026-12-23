//! Composes primary provider credentials with independently managed gateway OAuth credentials.

use std::sync::Arc;

use crate::GatewayAuthManager;
use crate::auth::ResolvedProviderAuth;
use crate::gateway_auth::GatewayHeaders;
use codex_api::AuthError;
use codex_api::AuthHeaderTelemetry;
use codex_api::AuthHeadersFuture;
use codex_api::AuthProvider;
use codex_api::AuthProviderFuture;
use codex_api::SharedAuthProvider;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OpenAiDelivery;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use http::HeaderMap;
use http::HeaderName;
use http::header::AUTHORIZATION;

pub(crate) async fn compose_auth(
    provider: &ModelProviderInfo,
    manager: Option<&std::result::Result<Arc<GatewayAuthManager>, String>>,
    mut resolved: ResolvedProviderAuth,
) -> Result<ResolvedProviderAuth> {
    let Some(config) = provider.gateway_oauth.as_ref() else {
        return Ok(resolved);
    };
    provider.validate().map_err(CodexErr::InvalidRequest)?;
    let manager = manager.ok_or_else(|| {
        CodexErr::InvalidRequest("gateway_oauth requires auth runtime configuration".into())
    })?;
    let manager = manager
        .as_ref()
        .map_err(|error| CodexErr::InvalidRequest(error.clone()))?;
    let gateway = manager.resolve_headers().await?;
    resolved.oauth = Arc::clone(&gateway.bindings);
    resolved.auth = Arc::new(CombinedAuth {
        primary: resolved.auth,
        openai_header: config
            .openai_delivery()
            .map(OpenAiDelivery::header_name)
            .transpose()
            .map_err(|reason| {
                CodexErr::InvalidRequest(format!("gateway_oauth.openai_delivery {reason}"))
            })?,
        gateway,
    });
    Ok(resolved)
}

struct CombinedAuth {
    primary: SharedAuthProvider,
    openai_header: Option<HeaderName>,
    gateway: GatewayHeaders,
}

impl CombinedAuth {
    fn check_openai_headers(&self, headers: &HeaderMap) -> std::result::Result<(), AuthError> {
        if let Some(name) = &self.openai_header
            && (headers.contains_key(name) || headers.contains_key(AUTHORIZATION))
        {
            // The forwarding step reads Authorization. Reject caller-supplied values
            // so only the OpenAI auth provider can supply the credential.
            return Err(AuthError::Build(format!(
                "The request already sets Authorization or {name}, which gateway_oauth.openai_delivery needs."
            )));
        }
        Ok(())
    }

    fn insert_gateway_headers(
        &self,
        headers: &mut HeaderMap,
    ) -> std::result::Result<(), AuthError> {
        self.gateway.check_sessions().map_err(AuthError::Build)?;
        if let Some(name) = &self.openai_header {
            if headers.contains_key(name) {
                return Err(AuthError::Build(format!(
                    "Primary auth already sets the {name} header."
                )));
            }
            let mut credential = headers.remove(AUTHORIZATION).ok_or_else(|| {
                AuthError::Build(
                    "No OpenAI credential is available for gateway_oauth.openai_delivery.".into(),
                )
            })?;
            credential.set_sensitive(true);
            headers.insert(name.clone(), credential);
        }
        for (name, value) in &self.gateway.headers {
            if headers.contains_key(name) {
                return Err(AuthError::Build(format!(
                    "The request already sets the {name} header. Choose a different header or cookie in gateway_oauth.delivery for the gateway token."
                )));
            }
            headers.insert(name.clone(), value.clone());
        }
        Ok(())
    }
}

impl AuthProvider for CombinedAuth {
    fn auth_header_telemetry(&self) -> std::result::Result<AuthHeaderTelemetry, AuthError> {
        self.primary.auth_header_telemetry()
    }

    fn add_auth_headers(&self, headers: &mut HeaderMap) -> std::result::Result<(), AuthError> {
        self.check_openai_headers(headers)?;
        self.primary.add_auth_headers(headers)?;
        self.insert_gateway_headers(headers)
    }

    fn apply_auth_headers(&self, headers: HeaderMap) -> AuthHeadersFuture<'_> {
        Box::pin(async move {
            self.check_openai_headers(&headers)?;
            let mut headers = self.primary.apply_auth_headers(headers).await?;
            self.insert_gateway_headers(&mut headers)?;
            Ok(headers)
        })
    }

    fn apply_auth(&self, request: codex_http_client::Request) -> AuthProviderFuture<'_> {
        Box::pin(async move {
            self.check_openai_headers(&request.headers)?;
            let mut request = self.primary.apply_auth(request).await?;
            self.insert_gateway_headers(&mut request.headers)?;
            Ok(request)
        })
    }
}
