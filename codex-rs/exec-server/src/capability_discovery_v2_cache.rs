//! Lazy V2 responses, cached per environment, executor session, cwd, and sandbox.
//! Invalidation replaces entries with empty forced loads; in-flight readers may finish with older results.
//! Consumers detect recovery and replacement by comparing discovery snapshots.
//! Reconciliation is shared per session. Only prewarm waits for it.

use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_async_utils::pending_completion;
use codex_otel::SessionTelemetry;
use codex_utils_path_uri::PathUri;
use tokio::sync::OnceCell;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::DiscoverV2CapabilitiesRequest;
use crate::DiscoverV2CapabilitiesResponse;
use crate::Environment;
use crate::ExecServerError;
use crate::FileSystemSandboxContext;
use crate::PLUGIN_RECONCILE_METHOD;
use crate::PluginReconcileResponse;

// Leave time for discovery within Core's five-second prewarm budget.
const PLUGIN_RECONCILE_TIMEOUT: Duration = Duration::from_secs(4);
const MIN_CACHED_DISCOVERY_CONTEXTS: usize = 16;
const INITIAL_DISCOVERY_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_DISCOVERY_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Shared by turn and idle consumers until Core explicitly invalidates discovery.
#[derive(Default)]
pub struct ExecutorCapabilityDiscoveryV2Cache {
    state: Arc<Mutex<DiscoveryState>>,
    capacity: AtomicUsize,
    telemetry: Option<Arc<SessionTelemetry>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExecutorPluginReconciliation {
    Disabled,
    Blocking,
    Background,
}

#[derive(Default)]
struct DiscoveryState {
    reconcile_entries: Vec<ReconcileCacheEntry>,
    discovery_entries: Vec<Arc<DiscoveryV2CacheEntry>>,
}

struct ReconcileCacheEntry {
    key: ExecutorSessionKey,
    load: Option<Arc<RetryableLoad<PluginReconcileResponse>>>,
    in_flight: Option<watch::Receiver<()>>,
    refresh_on_reply: bool,
}

#[derive(Clone)]
pub struct ExecutorSessionKey {
    environment: Weak<Environment>,
    session_id: Option<String>,
}

impl ExecutorSessionKey {
    pub async fn resolve(environment: &Arc<Environment>) -> Result<Self, ExecServerError> {
        Ok(Self {
            environment: Arc::downgrade(environment),
            session_id: environment.executor_session_id().await?,
        })
    }

    fn matches(&self, session: Option<&Self>) -> bool {
        session.is_none_or(|key| self == key)
    }
}

impl PartialEq for ExecutorSessionKey {
    fn eq(&self, other: &Self) -> bool {
        self.environment.ptr_eq(&other.environment) && self.session_id == other.session_id
    }
}

#[derive(Clone, PartialEq)]
struct DiscoveryCacheKey {
    session: ExecutorSessionKey,
    cwd: PathUri,
    sandbox: Option<FileSystemSandboxContext>,
}

struct DiscoveryV2CacheEntry {
    key: DiscoveryCacheKey,
    force_reload: bool,
    load: RetryableLoad<DiscoverV2CapabilitiesResponse>,
}

#[derive(Default)]
struct RetryableLoad<T> {
    response: OnceCell<Arc<T>>,
    failure: Mutex<Option<RetryableLoadFailure>>,
}

struct RetryableLoadFailure {
    error: Arc<ExecServerError>,
    attempts: u32,
    next_retry_at: Instant,
}

impl DiscoveryV2CacheEntry {
    fn force_reload(&self) -> Self {
        // Discard the old snapshot and cooldown, but retain the forced reload through retries.
        Self {
            key: self.key.clone(),
            force_reload: true,
            load: RetryableLoad::default(),
        }
    }
}

impl<T> RetryableLoad<T> {
    fn cooldown_error(&self) -> Option<Arc<ExecServerError>> {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|failure| Instant::now() < failure.next_retry_at)
            .map(|failure| Arc::clone(&failure.error))
    }

    async fn get_or_try_init<F>(
        &self,
        discover: impl FnOnce() -> F,
    ) -> Result<Arc<T>, Arc<ExecServerError>>
    where
        F: Future<Output = Result<T, ExecServerError>>,
    {
        self.response
            .get_or_try_init(|| async {
                // Check here so waiting callers don't immediately retry a failed request.
                if let Some(error) = self.cooldown_error() {
                    return Err(error);
                }
                let result = discover().await;
                let mut failure_state = self
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match result {
                    Ok(response) => {
                        *failure_state = None;
                        Ok(Arc::new(response))
                    }
                    Err(error) => {
                        let attempts = failure_state
                            .as_ref()
                            .map_or(1, |failure| failure.attempts.saturating_add(1));
                        let delay = INITIAL_DISCOVERY_RETRY_DELAY
                            .saturating_mul(2_u32.saturating_pow(attempts - 1))
                            .min(MAX_DISCOVERY_RETRY_DELAY);
                        let error = Arc::new(error);
                        *failure_state = Some(RetryableLoadFailure {
                            error: Arc::clone(&error),
                            attempts,
                            next_retry_at: Instant::now() + delay,
                        });
                        Err(error)
                    }
                }
            })
            .await
            .cloned()
    }
}

async fn reconcile_plugins(
    environment: &Environment,
    telemetry: Option<&SessionTelemetry>,
    state: &Mutex<DiscoveryState>,
    session: &ExecutorSessionKey,
) -> Result<PluginReconcileResponse, ExecServerError> {
    let result = tokio::time::timeout(PLUGIN_RECONCILE_TIMEOUT, environment.reconcile_plugins())
        .await
        .map_err(|_| ExecServerError::RpcTimedOut {
            method: PLUGIN_RECONCILE_METHOD.to_string(),
            timeout: PLUGIN_RECONCILE_TIMEOUT,
        })
        .flatten();
    // A partial reply can reveal an earlier install even while another plugin needs a retry.
    let received_reply = result.is_ok();
    let changed = result.as_ref().is_ok_and(|response| response.changed);
    // Count each attempt once, before partial responses enter the same backoff as RPC errors.
    let (outcome, result) = match result {
        Ok(response) if response.failed_remote_plugin_ids.is_empty() => ("complete", Ok(response)),
        Ok(response) => (
            "partial",
            Err(ExecServerError::Protocol(format!(
                "executor plugin reconciliation failed for {} plugins",
                response.failed_remote_plugin_ids.len()
            ))),
        ),
        Err(error) => ("failure", Err(error)),
    };
    {
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state
            .reconcile_entries
            .iter_mut()
            .find(|entry| entry.key == *session)
        {
            let refresh = entry.refresh_on_reply && received_reply;
            entry.refresh_on_reply = !received_reply;
            if changed || refresh {
                state.invalidate_discovery(Some(session));
            }
        }
    }
    if let Some(telemetry) = telemetry {
        telemetry.counter(
            "codex.plugins.executor.reconcile.result",
            /*inc*/ 1,
            &[("outcome", outcome)],
        );
    }
    result
}

impl DiscoveryState {
    fn invalidate_discovery(&mut self, session: Option<&ExecutorSessionKey>) {
        for entry in &mut self.discovery_entries {
            if entry.key.session.matches(session) {
                *entry = Arc::new(entry.force_reload());
            }
        }
    }

    fn invalidate_plugins(&mut self, session: Option<&ExecutorSessionKey>) {
        for entry in &mut self.reconcile_entries {
            if entry.key.matches(session) {
                entry.load = None;
            }
        }
        for entry in &mut self.discovery_entries {
            if entry.key.session.matches(session)
                && !self
                    .reconcile_entries
                    .iter()
                    .any(|reconcile| reconcile.key == entry.key.session)
            {
                *entry = Arc::new(entry.force_reload());
            }
        }
    }
}

impl ExecutorCapabilityDiscoveryV2Cache {
    pub fn with_telemetry(telemetry: SessionTelemetry) -> Self {
        Self {
            telemetry: Some(Arc::new(telemetry)),
            ..Self::default()
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, DiscoveryState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn start_reconciliation(
        &self,
        session: &ExecutorSessionKey,
        environment: &Arc<Environment>,
        environment_id: &str,
    ) -> Option<watch::Receiver<()>> {
        let mut state = self.state();
        let entries = &mut state.reconcile_entries;
        let index = if let Some(index) = entries.iter().position(|entry| entry.key == *session) {
            index
        } else {
            let capacity = self
                .capacity
                .load(Ordering::Relaxed)
                .max(MIN_CACHED_DISCOVERY_CONTEXTS);
            while entries.len() >= capacity {
                let Some(index) = entries
                    .iter()
                    .position(|entry| pending_completion(entry.in_flight.as_ref()).is_none())
                else {
                    break;
                };
                entries.remove(index);
            }
            entries.push(ReconcileCacheEntry {
                key: session.clone(),
                load: Some(Arc::default()),
                in_flight: None,
                refresh_on_reply: false,
            });
            entries.len() - 1
        };
        let entry = &mut entries[index];
        if let Some(wait) = pending_completion(entry.in_flight.as_ref()) {
            return Some(wait.clone());
        }
        entry.in_flight = None;
        let load = entry.load.get_or_insert_with(|| {
            // An earlier reply must not clear this refresh.
            entry.refresh_on_reply = true;
            Arc::default()
        });
        if load.response.initialized() || load.cooldown_error().is_some() {
            return None;
        }

        let (finished, wait) = watch::channel(());
        entry.in_flight = Some(wait.clone());
        let load = Arc::clone(load);
        let environment = Arc::clone(environment);
        let telemetry = self.telemetry.clone();
        let discovery_state = Arc::clone(&self.state);
        let session = session.clone();
        let environment_id = environment_id.to_owned();
        tokio::spawn(async move {
            if load
                .get_or_try_init(|| {
                    reconcile_plugins(
                        &environment,
                        telemetry.as_deref(),
                        &discovery_state,
                        &session,
                    )
                })
                .await
                .is_err()
            {
                tracing::warn!(environment_id, "executor plugin reconciliation failed");
            }
            drop(finished);
        });
        Some(wait)
    }

    /// Fits a complete environment selection; never shrinks during the cache's lifetime.
    pub fn ensure_capacity(&self, minimum: usize) {
        self.capacity.fetch_max(minimum, Ordering::Relaxed);
    }

    /// Reload one session or all sessions on the next lookup, across cwds and sandboxes.
    pub fn invalidate_discovery(&self, session: Option<&ExecutorSessionKey>) {
        self.state().invalidate_discovery(session);
    }

    /// Force discovery after reconciliation, even if unchanged.
    pub fn invalidate_plugins(&self, session: Option<&ExecutorSessionKey>) {
        self.state().invalidate_plugins(session);
    }

    /// Reuses successful inventories; failed loads retry on the first lookup after their cooldown.
    /// Cancellation adds no cooldown; explicit invalidation and new sessions start fresh loads.
    /// A connection error classification does not determine discovery's lifetime.
    /// Invalidation during a load applies to the next lookup, not its current readers.
    pub async fn discover(
        &self,
        environment_id: &str,
        environment: &Arc<Environment>,
        request: DiscoverV2CapabilitiesRequest,
    ) -> Result<Arc<DiscoverV2CapabilitiesResponse>, Arc<ExecServerError>> {
        self.discover_with_reconciliation(
            environment_id,
            environment,
            request,
            ExecutorPluginReconciliation::Disabled,
        )
        .await
    }

    pub async fn discover_with_reconciliation(
        &self,
        environment_id: &str,
        environment: &Arc<Environment>,
        mut request: DiscoverV2CapabilitiesRequest,
        reconciliation: ExecutorPluginReconciliation,
    ) -> Result<Arc<DiscoverV2CapabilitiesResponse>, Arc<ExecServerError>> {
        // Resolve startup/replacement before lookup; a resumed session keeps its cache entries.
        let session = ExecutorSessionKey::resolve(environment)
            .await
            .inspect_err(|_| {
                tracing::warn!(environment_id, "executor discovery V2 session unavailable");
            })?;
        if reconciliation != ExecutorPluginReconciliation::Disabled {
            while let Some(mut wait) =
                self.start_reconciliation(&session, environment, environment_id)
            {
                if reconciliation == ExecutorPluginReconciliation::Background {
                    break;
                }
                let _ = wait.changed().await;
            }
        }
        let key = DiscoveryCacheKey {
            session,
            cwd: request.cwd.clone(),
            sandbox: request.sandbox.clone(),
        };
        let entry = {
            let mut state = self.state();
            let entries = &mut state.discovery_entries;
            let matching = entries.iter().position(|entry| entry.key == key);
            if let Some(entry) = matching
                .map(|index| &entries[index])
                .filter(|_| !request.force_reload)
            {
                Arc::clone(entry)
            } else {
                if let Some(index) = matching {
                    entries.remove(index);
                }
                let entry = Arc::new(DiscoveryV2CacheEntry {
                    key,
                    force_reload: request.force_reload,
                    load: RetryableLoad::default(),
                });
                let capacity = self
                    .capacity
                    .load(Ordering::Relaxed)
                    .max(MIN_CACHED_DISCOVERY_CONTEXTS);
                // Existing readers retain their entries after replacement or eviction.
                if entries.len() >= capacity {
                    entries.remove(0);
                }
                entries.push(Arc::clone(&entry));
                entry
            }
        };
        entry
            .load
            .get_or_try_init(|| async {
                request.force_reload = entry.force_reload;
                environment
                    .discover_capabilities_v2(request)
                    .await
                    .inspect_err(|_| {
                        tracing::warn!(environment_id, "executor discovery V2 failed");
                    })
            })
            .await
    }
}

#[cfg(test)]
#[path = "capability_discovery_v2_cache_tests.rs"]
mod tests;
