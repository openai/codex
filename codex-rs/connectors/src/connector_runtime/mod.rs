//! Shared runtime snapshot for connector-backed MCP tools.
//!
//! The default runtime shares live catalogs by account and seeds them from disk.
//! Hosts can instead bind asynchronous tool storage to an individual connection.
//! Persisted tools can advertise a catalog during startup. Only live listings
//! publish to subscribers and supply executable tools.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::Context;
use codex_login::CodexAuth;
use codex_protocol::mcp::McpServerInfo;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha1::Digest;
use sha1::Sha1;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::watch;

pub use self::catalog_persistence::AppsCatalogLoad;
pub use self::catalog_persistence::AppsCatalogPersistence;
pub use self::catalog_persistence::AppsDiscoveryRevision;
pub use self::catalog_persistence::AppsMcpConfig;
use self::disk_persistence::DiskPersistence;
use self::disk_persistence::tools_cache_path;
use self::noop_persistence::NoopPersistence;

const MCP_TOOLS_CACHE_PUBLISH_DURATION_METRIC: &str = "codex.mcp.tools.cache_publish.duration_ms";

/// The current immutable tools for matching discovery inputs.
struct CatalogProvider<T> {
    scope: Vec<String>,
    startup: AsyncMutex<()>,
    updates: watch::Sender<Option<Arc<ConnectorRuntimeSnapshot<T>>>>,
}

impl<T> CatalogProvider<T> {
    fn discovery_scope(&self) -> Vec<String> {
        self.scope.iter().map(|part| sha1_hex(part)).collect()
    }
}

/// Values stored in the connector runtime's persisted tool snapshot.
///
/// The runtime uses the connector-owned Codex Apps cache layout for every
/// serializable, cloneable payload. Equality determines whether fresh results can
/// retain the previous storage and tool version, so it must include all metadata
/// that affects readers or prepared calls.
pub trait ConnectorRuntimePayload: Clone + PartialEq + Serialize + DeserializeOwned {}

impl<T> ConnectorRuntimePayload for T where T: Clone + PartialEq + Serialize + DeserializeOwned {}

/// The account and workspace identity of a connector runtime catalog.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectorRuntimeContextKey {
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
}

impl ConnectorRuntimeContextKey {
    pub fn personal(account_id: Option<String>, chatgpt_user_id: Option<String>) -> Self {
        Self {
            account_id,
            chatgpt_user_id,
            is_workspace_account: false,
        }
    }

    pub fn workspace(account_id: Option<String>, chatgpt_user_id: Option<String>) -> Self {
        Self {
            account_id,
            chatgpt_user_id,
            is_workspace_account: true,
        }
    }
}

/// Builds the connector runtime context key for the active Codex auth.
pub fn connector_runtime_context_key(auth: Option<&CodexAuth>) -> ConnectorRuntimeContextKey {
    let account_id = auth.and_then(CodexAuth::get_account_id);
    let chatgpt_user_id = auth.and_then(CodexAuth::get_chatgpt_user_id);
    if auth.is_some_and(CodexAuth::is_workspace_account) {
        ConnectorRuntimeContextKey::workspace(account_id, chatgpt_user_id)
    } else {
        ConnectorRuntimeContextKey::personal(account_id, chatgpt_user_id)
    }
}

/// Returns the persisted connector runtime tools cache path for the active auth identity.
pub fn connector_runtime_cache_path(codex_home: &Path, auth: Option<&CodexAuth>) -> PathBuf {
    let identity = ConnectorRuntimeIdentity {
        codex_home: codex_home.to_path_buf(),
        key: connector_runtime_context_key(auth),
    };
    tools_cache_path(&identity)
}

/// One atomically published connector runtime state.
///
/// Tools remain raw and in response order. Local and managed configuration is
/// intentionally applied by readers rather than persisted in this snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorRuntimeSnapshot<T> {
    tools: Arc<[T]>,
    tool_list_meta: Option<Arc<serde_json::Value>>,
    discovery_scope: Vec<String>,
    #[serde(default)]
    model_scoped: bool,
    refreshed_at: SystemTime,
    #[serde(skip)]
    generation: u64,
    #[serde(skip)]
    tools_version: u64,
}

impl<T> ConnectorRuntimeSnapshot<T> {
    pub fn shared_tool_list_meta(&self) -> Option<Arc<serde_json::Value>> {
        self.tool_list_meta.as_ref().map(Arc::clone)
    }

    pub fn tools(&self) -> &[T] {
        &self.tools
    }

    pub fn shared_tools(&self) -> Arc<[T]> {
        Arc::clone(&self.tools)
    }

    /// Advances only when tool definitions change, so equal refreshes preserve prepared calls.
    pub fn tools_version(&self) -> u64 {
        self.tools_version
    }

    pub fn refreshed_at(&self) -> SystemTime {
        self.refreshed_at
    }

    pub fn age(&self) -> Duration {
        SystemTime::now()
            .duration_since(self.refreshed_at)
            .unwrap_or_default()
    }
}

type RuntimeEntries<T> = HashMap<ConnectorRuntimeIdentity, Arc<ConnectorRuntimeEntry<T>>>;

/// Owns the persistence backend and, for local clients, the shared account entries.
#[derive(Clone)]
pub struct ConnectorRuntimeManager<T: ConnectorRuntimePayload> {
    entries: Option<Arc<Mutex<RuntimeEntries<T>>>>,
    persistence: Option<Arc<dyn AppsCatalogPersistence<T>>>,
}

impl<T: ConnectorRuntimePayload> Default for ConnectorRuntimeManager<T> {
    fn default() -> Self {
        Self {
            entries: Some(Arc::default()),
            persistence: Some(Arc::new(DiskPersistence)),
        }
    }
}

impl<T: ConnectorRuntimePayload> ConnectorRuntimeManager<T> {
    /// Shares live entries in memory for the lifetime of this manager.
    pub fn new_without_cache() -> Self {
        Self {
            entries: Some(Arc::default()),
            persistence: Some(Arc::new(NoopPersistence)),
        }
    }

    /// Disables the Apps catalog cache.
    pub fn without_shared_snapshot() -> Self {
        Self {
            entries: None,
            persistence: None,
        }
    }

    /// Give each Apps connection its own live entry backed by the same persistence.
    pub fn with_persistence(persistence: impl AppsCatalogPersistence<T> + 'static) -> Self {
        Self {
            entries: None,
            persistence: Some(Arc::new(persistence)),
        }
    }

    /// Whether connections for the same account and Codex home share an in-memory entry.
    /// Threads can have different discovery inputs even when they use the same persistence
    /// backend. In that case Core binds a private entry to each connection's MCP config.
    pub fn shares_account_snapshot(&self) -> bool {
        self.entries.is_some()
    }

    /// Compatibility name for downstream callers during the Core roll.
    pub fn shares_snapshot(&self) -> bool {
        self.shares_account_snapshot()
    }

    pub fn is_enabled(&self) -> bool {
        self.persistence.is_some()
    }
}

impl<T: ConnectorRuntimePayload + 'static> ConnectorRuntimeManager<T> {
    pub async fn load_snapshot(
        &self,
        codex_home: PathBuf,
        key: ConnectorRuntimeContextKey,
    ) -> Option<Arc<ConnectorRuntimeSnapshot<T>>> {
        self.context(
            ConnectorRuntimeIdentity { codex_home, key },
            /*mcp*/ None,
        )?
        .load_snapshot()
        .await
    }

    /// Bind a server to its catalog, or look up the shared account catalog if no
    /// server is specified. A private entry requires the server's MCP config.
    pub fn context(
        &self,
        identity: ConnectorRuntimeIdentity,
        mcp: Option<AppsMcpConfig>,
    ) -> Option<ConnectorRuntimeContext<T>> {
        let persistence = self.persistence.as_ref()?;
        let create_entry = |identity, mcp| {
            Arc::new(ConnectorRuntimeEntry::new(
                identity,
                mcp,
                Arc::clone(persistence),
            ))
        };
        let scope = mcp.as_ref().map(|config| config.client_scope.clone());
        let entry = match &self.entries {
            Some(entries) => lock_unpoisoned(entries)
                .entry(identity)
                .or_insert_with_key(|identity| create_entry(identity.clone(), /*mcp*/ None))
                .clone(),
            None => create_entry(identity, Some(mcp?)),
        };
        let context = ConnectorRuntimeContext {
            entry,
            live_catalog: None,
            discovery_model: None,
        };
        Some(match scope {
            Some(scope) => context.with_live_scope(scope),
            None => context,
        })
    }
}

/// Handle to a shared account entry or a private Apps connection.
#[derive(Clone)]
pub struct ConnectorRuntimeContext<T: ConnectorRuntimePayload> {
    entry: Arc<ConnectorRuntimeEntry<T>>,
    live_catalog: Option<Arc<CatalogProvider<T>>>,
    discovery_model: Option<String>,
}

impl<T: ConnectorRuntimePayload> ConnectorRuntimeContext<T> {
    /// Keep model-specific Apps listings separate from other chats.
    pub fn with_discovery_model(mut self, model: &str) -> Self {
        self.discovery_model = Some(model.to_owned());
        self.with_live_scope(format!("model:{model}"))
    }

    pub fn discovery_model(&self) -> Option<&str> {
        self.discovery_model.as_deref()
    }

    /// Groups executable catalogs by equivalent discovery inputs within this account/home.
    /// Include transport/auth, requested capabilities, and initialization results.
    /// Calling this again refines the existing scope; it does not replace it.
    /// Account-wide discovery reads are unaffected.
    pub fn with_live_scope(mut self, scope: String) -> Self {
        let mut scope_parts = self
            .live_catalog
            .as_ref()
            .map(|catalog| catalog.scope.clone())
            .unwrap_or_default();
        scope_parts.push(scope);
        let mut catalogs = lock_unpoisoned(&self.entry.live_catalogs);
        catalogs.retain(|_, catalog| catalog.strong_count() > 0);
        let catalog = catalogs.entry(scope_parts.clone()).or_default();
        self.live_catalog = Some(catalog.upgrade().unwrap_or_else(|| {
            let provider = Arc::new(CatalogProvider {
                scope: scope_parts,
                startup: AsyncMutex::default(),
                updates: watch::channel(None).0,
            });
            *catalog = Arc::downgrade(&provider);
            provider
        }));
        drop(catalogs);
        self
    }

    /// Detaches a server that opts out of live catalog sharing, including publication.
    pub fn without_live_scope(mut self) -> Self {
        self.live_catalog = None;
        if !self.shares_account_snapshot() {
            self.entry.snapshot.send_if_modified(|state| {
                if matches!(state, SnapshotState::Initial(..)) {
                    *state = SnapshotState::Empty;
                    return true;
                }
                false
            });
        }
        self
    }

    /// Lists and publishes startup tools. Only overlapping calls in the same live scope
    /// can join a fetch. If the listing fails or is cancelled, a waiter can use its own
    /// connection to retry. Opted-out clients keep the exact tools their server returned.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "serialize startup listings through publication within one discovery scope"
    )]
    pub async fn fetch_startup_tools(
        &self,
        server_info: &McpServerInfo,
        list: impl Future<Output = anyhow::Result<(Vec<T>, Option<Arc<serde_json::Value>>)>>,
    ) -> anyhow::Result<(Arc<[T]>, Option<Arc<serde_json::Value>>)> {
        let Some(catalog) = &self.live_catalog else {
            let ticket = self.begin_fetch(ConnectorRuntimeFetchSource::Startup);
            let (tools, meta) = list.await?;
            self.publish_runtime_if_newest_accepted(
                ticket,
                server_info,
                tools.clone(),
                meta.clone(),
            );
            return Ok((tools.into(), meta));
        };

        let updates = catalog.updates.subscribe();
        let _guard = catalog.startup.lock().await;
        // A peer may have published while this startup waited for the lock.
        if !updates.borrow().has_changed() {
            let ticket = self.begin_fetch(ConnectorRuntimeFetchSource::Startup);
            let (tools, meta) = list.await?;
            self.publish_runtime_if_newest_accepted(ticket, server_info, tools, meta);
        }
        // Account-wide discovery may have accepted a different scope's newer fetch.
        let current = catalog.updates.borrow();
        let snapshot = current
            .as_ref()
            .context("Apps tool catalog is unavailable after startup")?;
        Ok((snapshot.shared_tools(), snapshot.shared_tool_list_meta()))
    }

    /// Subscribes to accepted live tools without refetching or waiting for other clients.
    pub fn subscribe(&self) -> Option<watch::Receiver<Option<Arc<ConnectorRuntimeSnapshot<T>>>>> {
        self.live_catalog
            .as_ref()
            .map(|catalog| catalog.updates.subscribe())
    }

    /// Whether an account lookup can find this entry. A private entry belongs to one
    /// connection, so callers need that thread's MCP client to get its live tools.
    pub fn shares_account_snapshot(&self) -> bool {
        self.entry.mcp.is_none()
    }

    /// Use a live listing when available, otherwise join the entry's initial
    /// persistence read. A live publication wakes readers still waiting on storage.
    pub async fn load_snapshot(&self) -> Option<Arc<ConnectorRuntimeSnapshot<T>>> {
        let snapshot = self.entry.load_snapshot().await;
        if let Some(snapshot) = self.published_catalog_snapshot() {
            return Some(snapshot);
        }
        let mut snapshot = snapshot?;
        // A model-specific definition must never be used by another model or an
        // unscoped client. Account-wide inventory reads have no live catalog.
        if self.live_catalog.is_some() && snapshot.model_scoped != self.discovery_model.is_some() {
            return None;
        }
        if let Some(catalog) = &self.live_catalog
            && (snapshot.model_scoped || snapshot.tool_list_meta.is_some())
            && !snapshot
                .discovery_scope
                .starts_with(&catalog.discovery_scope())
        {
            if snapshot.model_scoped {
                return None;
            }
            Arc::make_mut(&mut snapshot).tool_list_meta = None;
        }
        Some(snapshot)
    }

    /// Inspect the live listing for this client's discovery scope while reading
    /// its ready tool catalog.
    pub fn published_catalog_snapshot(&self) -> Option<Arc<ConnectorRuntimeSnapshot<T>>> {
        self.live_catalog.as_ref()?.updates.borrow().clone()
    }

    /// Whether an initial read or a live listing has already supplied tools (for tracing).
    pub fn has_current_tools(&self) -> bool {
        match &*self.entry.snapshot.borrow() {
            SnapshotState::Empty => false,
            SnapshotState::Initial(_, load) => matches!(load.peek(), Some(Some(_))),
            SnapshotState::Live(_) => true,
        }
    }

    pub fn begin_fetch(&self, source: ConnectorRuntimeFetchSource) -> ConnectorRuntimeFetchTicket {
        let discovery_revision = if self.live_catalog.is_some() || self.shares_account_snapshot() {
            self.entry.discovery_revision()
        } else {
            None
        };
        ConnectorRuntimeFetchTicket {
            discovery_revision,
            generation: self
                .entry
                .next_fetch_generation
                .fetch_add(1, Ordering::Relaxed)
                + 1,
            source,
        }
    }

    pub fn cached_server_info(&self) -> Option<McpServerInfo> {
        self.entry
            .persistence
            .load_server_info(&self.entry.identity, self.entry.mcp.as_deref())
    }

    #[cfg(test)]
    fn tools_cache_path(&self) -> PathBuf {
        tools_cache_path(&self.entry.identity)
    }

    pub fn publish_runtime_if_newest_accepted(
        &self,
        ticket: ConnectorRuntimeFetchTicket,
        server_info: &McpServerInfo,
        tools: Vec<T>,
        tool_list_meta: Option<Arc<serde_json::Value>>,
    ) -> Arc<ConnectorRuntimeSnapshot<T>> {
        self.publish_runtime_if_newest_accepted_with(
            ticket,
            server_info,
            tools,
            tool_list_meta,
            |revision, info, snapshot| {
                if let Some(revision) = revision {
                    self.entry.persistence.store(
                        &self.entry.identity,
                        self.entry.mcp.as_deref(),
                        revision,
                        info,
                        snapshot,
                    );
                }
            },
        )
    }

    fn publish_runtime_if_newest_accepted_with(
        &self,
        ticket: ConnectorRuntimeFetchTicket,
        server_info: &McpServerInfo,
        tools: Vec<T>,
        tool_list_meta: Option<Arc<serde_json::Value>>,
        persist: impl FnOnce(
            Option<AppsDiscoveryRevision>,
            &McpServerInfo,
            Arc<ConnectorRuntimeSnapshot<T>>,
        ),
    ) -> Arc<ConnectorRuntimeSnapshot<T>> {
        let publish_start = Instant::now();
        let mut last_accepted_generation = lock_unpoisoned(&self.entry.last_accepted_generation);
        let prior = self
            .live_catalog
            .as_ref()
            .and_then(|catalog| catalog.updates.borrow().clone());
        let (tools, tools_version) = match prior {
            Some(prior)
                if prior.generation < ticket.generation && prior.tools() == tools.as_slice() =>
            {
                (prior.shared_tools(), prior.tools_version)
            }
            _ => (tools.into(), ticket.generation),
        };
        let snapshot = Arc::new(ConnectorRuntimeSnapshot {
            tool_list_meta,
            model_scoped: self.discovery_model.is_some(),
            discovery_scope: self
                .live_catalog
                .as_ref()
                .map(|catalog| catalog.discovery_scope())
                .unwrap_or_default(),
            tools,
            tools_version,
            refreshed_at: SystemTime::now(),
            generation: ticket.generation,
        });
        if let Some(live_catalog) = &self.live_catalog {
            live_catalog.updates.send_if_modified(|current| {
                if current
                    .as_ref()
                    .is_some_and(|current| current.generation >= ticket.generation)
                {
                    return false;
                }
                *current = Some(Arc::clone(&snapshot));
                true
            });
        }
        if ticket.generation <= *last_accepted_generation
            && let Some(snapshot) = self.entry.live_snapshot()
        {
            drop(last_accepted_generation);
            emit_duration(
                MCP_TOOLS_CACHE_PUBLISH_DURATION_METRIC,
                publish_start.elapsed(),
                &[("source", ticket.source.as_str()), ("result", "stale")],
            );
            return snapshot;
        }

        *last_accepted_generation = ticket.generation;
        self.entry
            .snapshot
            .send_replace(SnapshotState::Live(Arc::clone(&snapshot)));
        // Submit stores in accepted generation order.
        persist(
            ticket.discovery_revision,
            server_info,
            Arc::clone(&snapshot),
        );
        drop(last_accepted_generation);
        emit_duration(
            MCP_TOOLS_CACHE_PUBLISH_DURATION_METRIC,
            publish_start.elapsed(),
            &[("source", ticket.source.as_str()), ("result", "published")],
        );
        snapshot
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ConnectorRuntimeFetchSource {
    Startup,
    HardRefresh,
}

impl ConnectorRuntimeFetchSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::HardRefresh => "hard_refresh",
        }
    }
}

pub struct ConnectorRuntimeFetchTicket {
    discovery_revision: Option<AppsDiscoveryRevision>,
    generation: u64,
    source: ConnectorRuntimeFetchSource,
}

type SharedLoad<T> = Shared<BoxFuture<'static, Option<Arc<ConnectorRuntimeSnapshot<T>>>>>;

/// The initial read retains its result (hit or miss) until live publication or opt-out.
enum SnapshotState<T> {
    Empty,
    Initial(AppsDiscoveryRevision, SharedLoad<T>),
    Live(Arc<ConnectorRuntimeSnapshot<T>>),
}

/// All catalog state for a shared account or a private connection.
struct ConnectorRuntimeEntry<T: ConnectorRuntimePayload> {
    identity: ConnectorRuntimeIdentity,
    mcp: Option<Arc<AppsMcpConfig>>,
    persistence: Arc<dyn AppsCatalogPersistence<T>>,
    snapshot: watch::Sender<SnapshotState<T>>,
    next_fetch_generation: AtomicU64,
    last_accepted_generation: Mutex<u64>,
    live_catalogs: Mutex<HashMap<Vec<String>, Weak<CatalogProvider<T>>>>,
}

impl<T: ConnectorRuntimePayload> ConnectorRuntimeEntry<T> {
    fn new(
        identity: ConnectorRuntimeIdentity,
        mcp: Option<AppsMcpConfig>,
        persistence: Arc<dyn AppsCatalogPersistence<T>>,
    ) -> Self
    where
        T: 'static,
    {
        let mcp = mcp.map(Arc::new);
        let snapshot = match persistence.discovery_revision(&identity, mcp.as_deref()) {
            Some(revision) => {
                persistence.prefetch(&identity, mcp.as_deref(), revision);
                let load = Self::load_initial(
                    identity.clone(),
                    mcp.clone(),
                    Arc::clone(&persistence),
                    revision,
                );
                SnapshotState::Initial(revision, load.boxed().shared())
            }
            None => SnapshotState::Empty,
        };
        Self {
            identity,
            mcp,
            persistence,
            snapshot: watch::channel(snapshot).0,
            next_fetch_generation: AtomicU64::new(0),
            last_accepted_generation: Mutex::new(0),
            live_catalogs: Mutex::new(HashMap::new()),
        }
    }

    async fn load_initial(
        identity: ConnectorRuntimeIdentity,
        mcp: Option<Arc<AppsMcpConfig>>,
        persistence: Arc<dyn AppsCatalogPersistence<T>>,
        revision: AppsDiscoveryRevision,
    ) -> Option<Arc<ConnectorRuntimeSnapshot<T>>> {
        let snapshot = persistence
            .load(&identity, mcp.as_deref(), revision)
            .await?;
        if let Some(mcp) = mcp
            && snapshot.discovery_scope.first() != Some(&sha1_hex(&mcp.client_scope))
        {
            return None;
        }
        Some(Arc::new(snapshot))
    }

    fn discovery_revision(&self) -> Option<AppsDiscoveryRevision> {
        self.persistence
            .discovery_revision(&self.identity, self.mcp.as_deref())
    }

    fn live_snapshot(&self) -> Option<Arc<ConnectorRuntimeSnapshot<T>>> {
        match &*self.snapshot.borrow() {
            SnapshotState::Live(snapshot) => Some(Arc::clone(snapshot)),
            SnapshotState::Empty | SnapshotState::Initial(..) => None,
        }
    }

    async fn load_snapshot(&self) -> Option<Arc<ConnectorRuntimeSnapshot<T>>> {
        let mut changes = self.snapshot.subscribe();
        let (revision, load) = match &*changes.borrow_and_update() {
            SnapshotState::Empty => return None,
            SnapshotState::Live(snapshot) => return Some(Arc::clone(snapshot)),
            SnapshotState::Initial(revision, load) => (*revision, load.clone()),
        };
        if self.discovery_revision() != Some(revision) {
            return self.live_snapshot();
        }
        tokio::select! {
            biased;
            _ = changes.changed() => self.live_snapshot(),
            cached = load => {
                if self.discovery_revision() == Some(revision) && !changes.has_changed().ok()? {
                    cached
                } else {
                    self.live_snapshot()
                }
            }
        }
    }
}

/// Everything that decides whether two connector runtime clients can share a snapshot.
///
/// The auth key says whose runtime catalog we are reading. `codex_home` keeps
/// the persisted cache under the right home directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConnectorRuntimeIdentity {
    pub codex_home: PathBuf,
    pub key: ConnectorRuntimeContextKey,
}

fn sha1_hex(s: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(s.as_bytes());
    let sha1 = hasher.finalize();
    format!("{sha1:x}")
}

fn emit_duration(metric: &str, duration: Duration, tags: &[(&str, &str)]) {
    if let Some(metrics) = codex_otel::global() {
        let _ = metrics.record_duration(metric, duration, tags);
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

mod catalog_persistence;
mod disk_persistence;
mod noop_persistence;

#[cfg(test)]
mod tests;
