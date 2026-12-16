mod grant;
pub use grant::WorkloadGrant;
pub use grant::WorkloadGrantRoute;

use std::fmt;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClient;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpError;
use codex_http_client::RouteFailureClass;
use codex_http_client::TransportError;
use codex_http_client::bounded_response_bytes;
use serde::Deserialize;
use tokio::sync::Mutex;
use url::Host;
use url::Url;

use crate::WorkloadIdentityConfig;
use crate::WorkloadIdentityError;

const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
const JWT_BEARER_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const MAX_ACCESS_TOKEN_LIFETIME: Duration = Duration::from_secs(60 * 60);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSIENT_FAILURE_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Exchanges assertions and retains only the current short-lived access token in memory.
pub struct WorkloadIdentityExchange {
    network_policy: codex_http_client::NetworkPolicy,
    client: HttpClient,
    completed_attempts: AtomicU64,
    config: WorkloadIdentityConfig,
    state: Mutex<CacheState>,
    token_url: Url,
}

impl WorkloadIdentityExchange {
    /// Creates an exchange against a token URL selected by the trusted caller.
    ///
    /// HTTP is accepted only for loopback development servers. The supplied factory governs
    /// production proxy and custom-CA policy; loopback requests connect directly.
    pub fn new(
        config: WorkloadIdentityConfig,
        token_url: Url,
        http_client_factory: HttpClientFactory,
    ) -> Result<Self, WorkloadIdentityError> {
        let client = token_client(&token_url, &http_client_factory)?;
        Ok(Self {
            network_policy: http_client_factory.network_policy().clone(),
            client,
            completed_attempts: AtomicU64::new(0),
            config,
            state: Mutex::new(CacheState::default()),
            token_url,
        })
    }

    /// Returns a cached token when possible and otherwise performs one shared exchange.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the mutex intentionally provides single-flight exchange ownership"
    )]
    pub async fn resolve(&self) -> Result<WorkloadIdentityToken, WorkloadIdentityError> {
        let observed_attempts = self.completed_attempts.load(Ordering::Acquire);
        let mut state = self.state.lock().await;
        let now = Instant::now();
        if let Some(cached) = &state.cached
            && cached.refresh_at > now
            && let Some(token) = cached.token_at(now)
        {
            return Ok(token);
        }
        if self.completed_attempts.load(Ordering::Acquire) != observed_attempts {
            if let Some(error) = state.last_attempt_error.clone() {
                return Err(error);
            }
            if let Some(token) = state
                .cached
                .as_ref()
                .and_then(|cached| cached.token_at(now))
            {
                return Ok(token);
            }
        }
        let valid_from = Instant::now();
        let result = match self.exchange_uncached().await {
            Ok(token) => state.store(token, valid_from, Instant::now()),
            Err(error) if error.is_transient() => {
                let now = Instant::now();
                match state.cached.as_mut() {
                    Some(cached) if cached.expires_at > now => {
                        cached.refresh_at =
                            std::cmp::min(now + TRANSIENT_FAILURE_RETRY_DELAY, cached.expires_at);
                        cached
                            .token_at(now)
                            .ok_or(WorkloadIdentityError::InvalidExchangeResponse)
                    }
                    _ => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        self.complete_attempt(&mut state, result.as_ref().err());
        result
    }

    /// Exchanges after a downstream service rejects `observed_token_version`.
    ///
    /// Concurrent callers that rejected the same token share the first caller's result.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the mutex intentionally provides single-flight exchange ownership"
    )]
    pub async fn refresh(
        &self,
        observed_token_version: u64,
    ) -> Result<WorkloadIdentityToken, WorkloadIdentityError> {
        let observed_attempts = self.completed_attempts.load(Ordering::Acquire);
        let mut state = self.state.lock().await;
        if state.token_generation != observed_token_version
            && let Some(token) = state
                .cached
                .as_ref()
                .and_then(|cached| cached.token_at(Instant::now()))
        {
            return Ok(token);
        }
        if self.completed_attempts.load(Ordering::Acquire) != observed_attempts
            && let Some(error) = state.last_attempt_error.clone()
        {
            return Err(error);
        }

        state.cached = None;
        let valid_from = Instant::now();
        let result = self
            .exchange_uncached()
            .await
            .and_then(|token| state.store(token, valid_from, Instant::now()));
        self.complete_attempt(&mut state, result.as_ref().err());
        result
    }

    /// Drops the cached token only when it is still the token the caller rejected.
    pub async fn invalidate_if_current(&self, observed_token_version: u64) {
        let mut state = self.state.lock().await;
        if state.token_generation == observed_token_version {
            state.cached = None;
            state.last_attempt_error = None;
        }
    }

    fn complete_attempt(&self, state: &mut CacheState, error: Option<&WorkloadIdentityError>) {
        state.last_attempt_error = error.cloned();
        self.completed_attempts.fetch_add(1, Ordering::Release);
    }

    async fn exchange_uncached(&self) -> Result<WorkloadIdentityToken, WorkloadIdentityError> {
        self.request_wif::<TokenExchangeResponse>(/*broker_issuer*/ None)
            .await?
            .into_token()
    }

    async fn request_wif<T: serde::de::DeserializeOwned>(
        &self,
        broker_issuer: Option<&str>,
    ) -> Result<T, WorkloadIdentityError> {
        let permit = self.network_policy.acquire(&self.token_url)?;
        permit
            .run(async {
                let assertion = self.config.assertion_source.acquire().await?;
                let body = {
                    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                    serializer
                        .append_pair("grant_type", JWT_BEARER_GRANT_TYPE)
                        .append_pair("assertion", &assertion)
                        .append_pair("federation_rule_id", &self.config.federation_rule_id);
                    if let Some(context) = &self.config.workload_identity_context {
                        serializer.append_pair("workload_identity_context", context);
                    }
                    if let Some(issuer) = broker_issuer {
                        serializer
                            .append_pair("requested_token_type", grant::WAG)
                            .append_pair("broker_issuer", issuer);
                    }
                    serializer.finish()
                };
                post_form(&self.client, &self.token_url, body).await
            })
            .await?
    }
}

fn token_client(
    token_url: &Url,
    http_client_factory: &HttpClientFactory,
) -> Result<HttpClient, WorkloadIdentityError> {
    let is_loopback = validate_token_url(token_url)?;
    let builder = HttpClientBuilder::new()
        .without_redirects()
        .without_request_logging();
    let client = if is_loopback {
        builder
            .build_direct()
            .map_err(|_| WorkloadIdentityError::HttpClientConfiguration)
    } else {
        builder
            .build_respecting_outbound_proxy_policy(
                http_client_factory,
                token_url.as_str(),
                ClientRouteClass::Auth,
            )
            .map_err(|_| WorkloadIdentityError::HttpClientConfiguration)
    }?;
    Ok(client)
}

async fn post_form<T: serde::de::DeserializeOwned>(
    client: &HttpClient,
    token_url: &Url,
    body: String,
) -> Result<T, WorkloadIdentityError> {
    let response = client
        .post(token_url.as_str())
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(classify_exchange_request_error)?;
    if !response.status().is_success() {
        return Err(WorkloadIdentityError::ExchangeRejected(
            response.status().as_u16(),
        ));
    }
    let bytes = bounded_response_bytes(response, MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| match error {
            TransportError::ResponseTooLarge { .. } => {
                WorkloadIdentityError::InvalidExchangeResponse
            }
            _ => WorkloadIdentityError::ExchangeUnavailable,
        })?;
    decode_object(&bytes)
}

// Serde also accepts positional arrays for structs. OAuth and JWT fields must be named.
fn decode_object<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, WorkloadIdentityError> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(WorkloadIdentityError::InvalidExchangeResponse);
    }
    serde_json::from_slice(bytes).map_err(|_| WorkloadIdentityError::InvalidExchangeResponse)
}

#[test]
fn token_objects_require_named_fields() {
    #[derive(Deserialize)]
    struct Pair {
        typ: String,
        alg: String,
    }
    let pair: Pair = decode_object(br#" {"typ":"oauth-wag+jwt","alg":"ES256"}"#).unwrap();
    pretty_assertions::assert_eq!(pair.typ, "oauth-wag+jwt");
    pretty_assertions::assert_eq!(pair.alg, "ES256");
    assert!(decode_object::<Pair>(br#"["oauth-wag+jwt","ES256"]"#).is_err());
    assert!(decode_object::<Pair>(br#"{"typ":"x","typ":"y","alg":"a"}"#).is_err());
}

fn classify_exchange_request_error(error: HttpError) -> WorkloadIdentityError {
    if error.failure_class() == Some(RouteFailureClass::TlsError) {
        WorkloadIdentityError::ExchangeTlsFailure
    } else {
        WorkloadIdentityError::ExchangeUnavailable
    }
}

fn validate_token_url(url: &Url) -> Result<bool, WorkloadIdentityError> {
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(WorkloadIdentityError::InvalidTokenUrl);
    }
    let is_loopback = match url.host().ok_or(WorkloadIdentityError::InvalidTokenUrl)? {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(address) => address.is_loopback(),
        Host::Ipv6(address) => address.is_loopback(),
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback) {
        return Err(WorkloadIdentityError::InvalidTokenUrl);
    }
    Ok(is_loopback)
}

#[derive(Default)]
struct CacheState {
    cached: Option<CachedToken>,
    last_attempt_error: Option<WorkloadIdentityError>,
    token_generation: u64,
}

impl CacheState {
    fn store(
        &mut self,
        mut token: WorkloadIdentityToken,
        valid_from: Instant,
        now: Instant,
    ) -> Result<WorkloadIdentityToken, WorkloadIdentityError> {
        let token_generation = self.token_generation.saturating_add(1);
        token.version = token_generation;
        let cached = CachedToken::new(token, valid_from);
        let token = cached
            .token_at(now)
            .ok_or(WorkloadIdentityError::InvalidExchangeResponse)?;
        self.cached = Some(cached);
        self.token_generation = token_generation;
        Ok(token)
    }
}

struct CachedToken {
    expires_at: Instant,
    refresh_at: Instant,
    token: WorkloadIdentityToken,
}

impl CachedToken {
    fn new(token: WorkloadIdentityToken, valid_from: Instant) -> Self {
        let lifetime = Duration::from_secs(token.expires_in);
        let refresh_margin = std::cmp::min(Duration::from_secs(120), lifetime / 2);
        Self {
            expires_at: valid_from + lifetime,
            refresh_at: valid_from + lifetime.saturating_sub(refresh_margin),
            token,
        }
    }

    fn token_at(&self, now: Instant) -> Option<WorkloadIdentityToken> {
        let remaining = self.expires_at.checked_duration_since(now)?;
        if remaining.is_zero() {
            return None;
        }
        let mut token = self.token.clone();
        token.expires_in = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() != 0));
        Some(token)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct WorkloadIdentityToken {
    pub access_token: String,
    pub expires_in: u64,
    pub metadata: WorkloadIdentityMetadata,
    version: u64,
}

/// Product and identity resolved by the federation rule's token exchange.
#[derive(Clone, PartialEq, Eq)]
pub enum WorkloadIdentityMetadata {
    Chatgpt(ChatgptTokenMetadata),
    Api(ApiTokenMetadata),
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct ApiTokenMetadata {
    pub api_organization_id: String,
    pub api_project_id: String,
    pub user_id: String,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct ChatgptTokenMetadata {
    pub chatgpt_account_id: String,
    pub chatgpt_account_user_id: String,
    pub chatgpt_plan_type: Option<String>,
    pub scope: String,
    pub user_id: String,
}

impl WorkloadIdentityToken {
    pub fn version(&self) -> u64 {
        self.version
    }
}

impl fmt::Debug for WorkloadIdentityToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkloadIdentityToken")
            .field("access_token", &"[redacted]")
            .field("expires_in", &self.expires_in)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkloadIdentityProduct {
    #[default]
    Chatgpt,
    Api,
}

#[derive(Deserialize)]
struct TokenExchangeResponse {
    access_token: String,
    expires_in: u64,
    issued_token_type: String,
    token_type: String,
    // Older ChatGPT token endpoints omit the product marker.
    #[serde(default)]
    wif_product: WorkloadIdentityProduct,
    #[serde(flatten)]
    metadata: serde_json::Value,
}

impl TokenExchangeResponse {
    fn into_token(self) -> Result<WorkloadIdentityToken, WorkloadIdentityError> {
        let lifetime = Duration::from_secs(self.expires_in);
        if self.access_token.trim().is_empty()
            || self.issued_token_type != ACCESS_TOKEN_TYPE
            || !self.token_type.eq_ignore_ascii_case("bearer")
            || lifetime.is_zero()
            || lifetime > MAX_ACCESS_TOKEN_LIFETIME
        {
            return Err(WorkloadIdentityError::InvalidExchangeResponse);
        }
        let metadata = match self.wif_product {
            WorkloadIdentityProduct::Chatgpt => {
                let metadata: ChatgptTokenMetadata = serde_json::from_value(self.metadata)
                    .map_err(|_| WorkloadIdentityError::InvalidExchangeResponse)?;
                if metadata.scope.trim().is_empty()
                    || metadata.chatgpt_account_id.trim().is_empty()
                    || metadata.chatgpt_account_user_id.trim().is_empty()
                    || metadata.user_id.trim().is_empty()
                    || metadata
                        .chatgpt_plan_type
                        .as_deref()
                        .is_some_and(|plan_type| plan_type.trim().is_empty())
                {
                    return Err(WorkloadIdentityError::InvalidExchangeResponse);
                }
                WorkloadIdentityMetadata::Chatgpt(metadata)
            }
            WorkloadIdentityProduct::Api => {
                let metadata: ApiTokenMetadata = serde_json::from_value(self.metadata)
                    .map_err(|_| WorkloadIdentityError::InvalidExchangeResponse)?;
                if metadata.api_organization_id.trim().is_empty()
                    || metadata.api_project_id.trim().is_empty()
                    || metadata.user_id.trim().is_empty()
                {
                    return Err(WorkloadIdentityError::InvalidExchangeResponse);
                }
                WorkloadIdentityMetadata::Api(metadata)
            }
        };
        Ok(WorkloadIdentityToken {
            access_token: self.access_token,
            expires_in: self.expires_in,
            metadata,
            version: 0,
        })
    }
}

#[cfg(test)]
#[path = "workload_identity_tests.rs"]
mod tests;
