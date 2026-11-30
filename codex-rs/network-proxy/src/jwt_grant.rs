//! A host-attached JWT grant exposes a decodeable alias and refreshes the upstream
//! bearer only after the proxy has admitted a request for that alias.

use crate::jwt_presentation::JwtProjection;
use crate::jwt_presentation::parse_source_jwt;
use anyhow::Result;
use anyhow::anyhow;
use rama_http::HeaderValue;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

type Refresh = dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync;

/// A single host-authorized grant. Only the alias may be given to a child.
///
/// The owner authenticates each source token and binds its refresh operation to
/// a fixed issuer and grant. A URL, key ID, or claim from a guest is never a
/// refresh input. The owner must revoke the grant when the attachment is unlinked.
pub struct JwtBearerGrant {
    alias: String,
    disclosed_claims: Vec<String>,
    projection: JwtProjection,
    refresh: Arc<Refresh>,
    // Zero means permanently revoked. Invalidation makes cached and in-flight
    // results unusable without waiting for the provider's refresh to finish.
    generation: watch::Sender<u64>,
    cache: Mutex<Cache>,
}

struct Cache {
    token: Option<ResolvedJwt>,
    // Polling the stored handle is cancellation-safe: dropping an HTTP request
    // leaves the issuer transaction running and the next waiter can finish it.
    pending: Option<JoinHandle<Option<ResolvedJwt>>>,
}

struct RevokeOnFailure<'a>(Option<&'a watch::Sender<u64>>);

impl Drop for RevokeOnFailure<'_> {
    fn drop(&mut self) {
        if let Some(lifecycle) = self.0 {
            lifecycle.send_replace(0);
        }
    }
}

#[derive(Clone)]
pub(crate) struct ResolvedJwt {
    bearer: HeaderValue,
    expires_at: i64,
    generation: u64,
    lifecycle: watch::Receiver<u64>,
}

impl ResolvedJwt {
    fn is_current(&self) -> bool {
        self.lifecycle.has_changed().is_ok()
            && self.generation == *self.lifecycle.borrow()
            && self.expires_at > OffsetDateTime::now_utc().unix_timestamp()
    }

    pub(crate) fn into_header_if_current(self) -> Option<HeaderValue> {
        self.is_current().then_some(self.bearer)
    }

    fn from_token(
        token: &str,
        expires_at: i64,
        generation: u64,
        lifecycle: watch::Receiver<u64>,
    ) -> Option<Self> {
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
        bearer.set_sensitive(true);
        Some(Self {
            bearer,
            expires_at,
            generation,
            lifecycle,
        })
    }
}

impl JwtBearerGrant {
    /// Attaches a token received directly from the trusted provider. An expired
    /// token can establish identity, but the first redemption must refresh it.
    /// The projection exposes only explicitly named scalar claims to the guest.
    /// The provider persists any rotated refresh credential before returning.
    /// A failed or ambiguous exchange permanently withdraws the attachment.
    pub fn new<F, Fut>(
        initial_token: &str,
        disclosed_claims: Vec<String>,
        refresh: F,
    ) -> Result<Self>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Option<String>> + Send + 'static,
    {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let (expires_at, projection) = parse_source_jwt(initial_token, &disclosed_claims, now)
            .ok_or_else(|| anyhow!("invalid host JWT or claim disclosure policy"))?;
        let generation = 1;
        let (lifecycle, receiver) = watch::channel(generation);
        let cached = if expires_at > now {
            Some(
                ResolvedJwt::from_token(initial_token, expires_at, generation, receiver)
                    .ok_or_else(|| anyhow!("invalid host JWT bearer"))?,
            )
        } else {
            None
        };
        Ok(Self {
            alias: projection.new_alias()?,
            disclosed_claims,
            projection,
            refresh: Arc::new(move || Box::pin(refresh())),
            generation: lifecycle,
            cache: Mutex::new(Cache {
                token: cached,
                pending: None,
            }),
        })
    }

    /// The guest-visible compact token. Only the complete alias is redeemable.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Requests a fresh access token on the next authorized use, even before expiry.
    pub fn invalidate_access_token(&self) {
        self.generation.send_modify(|generation| {
            if *generation != 0 {
                *generation = generation.checked_add(1).unwrap_or(0);
            }
        });
    }

    /// Permanently withdraws the attachment, including outstanding refreshes.
    pub fn revoke(&self) {
        self.generation.send_replace(0);
    }

    pub(crate) fn is_active(&self) -> bool {
        *self.generation.borrow() != 0
    }

    pub(crate) async fn resolve(&self) -> Option<ResolvedJwt> {
        let mut changes = self.generation.subscribe();
        let generation = *changes.borrow_and_update();
        if generation == 0 {
            return None;
        }
        tokio::select! {
            biased;
            _ = changes.changed() => None,
            result = self.resolve_generation(generation) => result,
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "one waiter owns the shared refresh handle; revocation wakes waiters independently"
    )]
    async fn resolve_generation(&self, generation: u64) -> Option<ResolvedJwt> {
        let mut cache = self.cache.lock().await;
        loop {
            if *self.generation.borrow() != generation {
                return None;
            }
            if let Some(token) = &cache.token
                && token.is_current()
            {
                return Some(token.clone());
            }
            cache.token = None;
            let handle = cache.pending.get_or_insert_with(|| {
                let refresh = Arc::clone(&self.refresh);
                let lifecycle = self.generation.clone();
                let disclosed = self.disclosed_claims.clone();
                let expected = self.projection.clone();
                tokio::spawn(async move {
                    // Unlink can win between queueing the task and its first poll.
                    if *lifecycle.borrow() == 0 {
                        return None;
                    }
                    // A callback may spend its refresh credential before it returns a future.
                    // Revoke on failure or unwind even when the initiating request has gone.
                    let mut revoke = RevokeOnFailure(Some(&lifecycle));
                    let resolved = tokio::time::timeout(REFRESH_TIMEOUT, refresh())
                        .await
                        .ok()
                        .flatten()
                        .and_then(|token| {
                            let now = OffsetDateTime::now_utc().unix_timestamp();
                            let (expires_at, projection) =
                                parse_source_jwt(&token, &disclosed, now)?;
                            if projection != expected || expires_at <= now {
                                return None;
                            }
                            ResolvedJwt::from_token(
                                &token,
                                expires_at,
                                generation,
                                lifecycle.subscribe(),
                            )
                        });
                    if resolved.is_some() {
                        revoke.0 = None;
                    }
                    resolved
                })
            });
            let finished = handle.await;
            cache.pending = None;
            let Ok(Some(resolved)) = finished else {
                self.revoke();
                return None;
            };
            if resolved.generation != generation {
                continue;
            }
            if !resolved.is_current() {
                return None;
            }
            cache.token = Some(resolved.clone());
            return Some(resolved);
        }
    }
}

#[cfg(test)]
#[path = "jwt_grant_tests.rs"]
mod tests;
