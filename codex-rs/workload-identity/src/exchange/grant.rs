//! One-shot WIF grant exchange. Only the enterprise grant can leave this module.
//! HTTPS authenticates both responses. JWT parsing checks consistency, not signatures:
//! the broker and downstream authorization server verify their respective input grants.

use std::fmt;
use std::time::UNIX_EPOCH;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use codex_http_client::HttpClientFactory;
use serde::Deserialize;
use serde::Serialize;
use url::Url;
use url::form_urlencoded;

use super::WorkloadIdentityExchange;
use super::WorkloadIdentityProduct;
use super::post_form;
use super::token_client;
use super::validate_token_url;
use crate::WorkloadIdentityError;
use crate::WorkloadIdentityError::InvalidExchangeResponse as Invalid;

pub(super) const WAG: &str = "urn:ietf:params:oauth:token-type:wag";
const EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";

/// Selected from trusted managed requirements, never from a token response.
pub struct WorkloadGrantRoute {
    pub federation_rule_id: String,
    pub workspace_id: String,
    pub wif_token_endpoint: String,
    pub platform_issuer: String,
    pub broker_issuer: String,
    pub broker_token_endpoint: String,
    pub partner_issuer: String,
}

/// The sole credential returned to the calling workload. Never persist as login state.
#[derive(Serialize)]
pub struct WorkloadGrant {
    assertion: String,
}

impl fmt::Debug for WorkloadGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WorkloadGrant([redacted])")
    }
}

#[derive(Deserialize)]
struct GrantResponse {
    access_token: String,
    issued_token_type: String,
    token_type: String,
    expires_in: u64,
    expires_at: Option<u64>,
    broker_token_endpoint: Option<String>,
    broker_issuer: Option<String>,
    scope: Option<serde::de::IgnoredAny>,
    resource: Option<serde::de::IgnoredAny>,
    partner_issuer: Option<String>,
    chatgpt_account_id: Option<String>,
    wif_product: Option<WorkloadIdentityProduct>,
    refresh_token: Option<serde::de::IgnoredAny>,
    id_token: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Header {
    typ: String,
    alg: String,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    jti: String,
    scope: Option<String>,
    resource: Option<serde::de::IgnoredAny>,
    nbf: Option<u64>,
    iat: u64,
    exp: u64,
    platform_iss: Option<String>,
}

fn decode<T: serde::de::DeserializeOwned>(part: &str) -> Result<T, WorkloadIdentityError> {
    super::decode_object(&URL_SAFE_NO_PAD.decode(part).map_err(|_| Invalid)?)
}

// Allow clock skew only for issuance. Never extend expiry.
fn valid_window(iat: u64, exp: u64, expires_in: u64, now: u64) -> bool {
    const MAX_ISSUER_LEAD_SECS: u64 = 5;
    iat.saturating_sub(now) <= MAX_ISSUER_LEAD_SECS
        && exp > now
        && expires_in > 0
        && (expires_in..=60).contains(&exp.saturating_sub(iat))
}

#[test]
fn grant_window_bounds_future_issuance_without_extending_expiry() {
    let valid = |iat, exp, ttl| valid_window(iat, exp, ttl, /*now*/ 100);
    assert!(valid(105, 165, 60));
    assert!(!valid(106, 166, 60));
    assert!(!valid(105, 104, 1));
    assert!(!valid(99, 100, 1));
    assert!(!valid(100, 161, 60));
    assert!(!valid(100, 160, 0));
}

impl GrantResponse {
    fn claims(&self) -> Result<Claims, WorkloadIdentityError> {
        if self.issued_token_type != WAG
            || !self.token_type.eq_ignore_ascii_case("N_A")
            || self.refresh_token.is_some()
            || self.id_token.is_some()
            || self.access_token.len() > 16 * 1024
        {
            return Err(Invalid);
        }
        let mut parts = self.access_token.split('.');
        let header: Header = decode(parts.next().ok_or(Invalid)?)?;
        let claims: Claims = decode(parts.next().ok_or(Invalid)?)?;
        let signature = parts.next().ok_or(Invalid)?;
        let now = UNIX_EPOCH.elapsed().map_err(|_| Invalid)?.as_secs();
        if parts.next().is_some()
            || signature.is_empty()
            || URL_SAFE_NO_PAD.decode(signature).is_err()
            || !(header.typ.eq_ignore_ascii_case("oauth-wag+jwt")
                || header.typ.eq_ignore_ascii_case("application/oauth-wag+jwt"))
            || !matches!(header.alg.as_str(), "ES256" | "RS256" | "PS256")
            || claims.iss.is_empty()
            || claims.sub.is_empty()
            || claims.aud.is_empty()
            || claims.jti.is_empty()
            || claims.scope.as_deref().is_some_and(|s| s.trim().is_empty())
            || claims.nbf.is_some_and(|nbf| nbf > now)
            || !valid_window(claims.iat, claims.exp, self.expires_in, now)
            || self.expires_at.unwrap_or(claims.exp) != claims.exp
        {
            return Err(Invalid);
        }
        Ok(claims)
    }
}

impl WorkloadIdentityExchange {
    /// Request a fresh grant, bypassing the inference cache and retry logic.
    /// The broker must use the application's outbound policy, not the login bootstrap route.
    pub async fn workload_grant(
        &self,
        route: &WorkloadGrantRoute,
        broker_factory: &HttpClientFactory,
    ) -> Result<WorkloadGrant, WorkloadIdentityError> {
        if route.workspace_id.trim().is_empty()
            || route.federation_rule_id != self.config.federation_rule_id
            || route.broker_issuer == route.partner_issuer
            || route.platform_issuer == route.broker_issuer
        {
            return Err(Invalid);
        }
        let local = validate_token_url(&self.token_url)?;
        let parse = |value: &str| {
            // Reject malformed URLs even when the URL parser could repair them.
            let malformed = std::cell::Cell::new(false);
            let url = Url::options()
                .syntax_violation_callback(Some(&|_| malformed.set(true)))
                .parse(value)
                .map_err(|_| Invalid)?;
            if malformed.get()
                || value.contains(|c: char| c.is_whitespace() || c.is_control())
                || (validate_token_url(&url)? && !local)
            {
                return Err(Invalid);
            }
            Ok(url)
        };
        let endpoint = parse(&route.broker_token_endpoint)?;
        parse(&route.platform_issuer)?;
        parse(&route.broker_issuer)?;
        parse(&route.partner_issuer)?;
        if parse(&route.wif_token_endpoint)? != self.token_url || endpoint == self.token_url {
            return Err(Invalid);
        }

        // Holding the broker permit across WIF lets revocation stop an in-flight request.
        if !self.network_policy.is_managed() || !broker_factory.network_policy().is_managed() {
            return Err(codex_http_client::NetworkPolicyDenied::Unavailable.into());
        }
        let permit = broker_factory.network_policy().acquire(&endpoint)?;
        let first: GrantResponse = permit
            .run(self.request_wif(Some(&route.broker_issuer)))
            .await??;
        let platform = first.claims()?;
        if let Some(advertised) = first.broker_token_endpoint
            && parse(&advertised).map_err(|_| Invalid)? != endpoint
        {
            return Err(Invalid);
        }
        if !matches!(first.wif_product, Some(WorkloadIdentityProduct::Chatgpt))
            || first.expires_at != Some(platform.exp)
            || first.chatgpt_account_id.as_deref() != Some(route.workspace_id.as_str())
            || platform.iss != route.platform_issuer
            || platform.aud != route.broker_issuer
            // Accept only unscoped platform grants. The broker determines downstream permissions.
            || first.scope.is_some()
            || first.resource.is_some()
            || first.broker_issuer.is_some_and(|issuer| issuer != route.broker_issuer)
            || platform.scope.is_some()
            || platform.resource.is_some()
            || first.partner_issuer.is_some_and(|issuer| issuer != route.partner_issuer)
        {
            return Err(Invalid);
        }
        // Never derive a credential destination or a target audience from the reply.
        let client = token_client(&endpoint, broker_factory)?;
        let audience = route.partner_issuer.as_str();
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", EXCHANGE)
            .append_pair("subject_token", &first.access_token)
            .append_pair("subject_token_type", WAG)
            .append_pair("requested_token_type", WAG)
            .append_pair("audience", audience)
            .finish();
        let second: GrantResponse = permit.run(post_form(&client, &endpoint, body)).await??;
        let enterprise = second.claims()?;
        if enterprise.aud != audience
            || enterprise.iss != platform.aud
            || enterprise.platform_iss.as_deref() != Some(platform.iss.as_str())
            || enterprise.exp > platform.exp
            || enterprise.jti == platform.jti
        {
            return Err(Invalid);
        }
        Ok(WorkloadGrant {
            assertion: second.access_token,
        })
    }
}

#[cfg(test)]
#[path = "grant_tests.rs"]
mod tests;
