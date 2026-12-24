//! Runtime support for Model Context Protocol (MCP) servers.
//!
//! This module contains the thread-owned MCP runtime and data that describes the
//! environment in which MCP servers execute. Transport startup lives in
//! [`crate::rmcp_client`] and connection-set behavior lives in
//! [`crate::connection_manager`]. Registry removal revokes EMA authority before
//! the thread becomes untracked. Client targets resolve against the same runtime
//! publication whose connections execute the operation.

#[cfg(test)]
#[path = "runtime/apps_tool_refresh_tests.rs"]
mod apps_tool_refresh_tests;
mod status;
pub use status::McpStatusSelection;

#[cfg(test)]
#[path = "runtime_shared_connection_tests.rs"]
mod shared_connection_tests;

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use arc_swap::ArcSwap;
use async_channel::Sender;
use codex_config::types::McpServerDisabledReason;
use codex_connectors::ConnectorRuntimeContextKey;
use codex_connectors::ConnectorRuntimeManager;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::HttpClient;
use codex_exec_server::RouteAwareHttpClient;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_protocol::ThreadId;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::mcp::McpResourceOriginCheckpoint;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::with_http_headers_helper;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use rmcp::model::RequestId;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::McpConfig;
use crate::McpServerKey;
use crate::binding::McpBinding;
use crate::binding::McpBindingCatalog;
use crate::binding::PreparedMcpCall;
use crate::client_tool_catalog::CodexAppsToolSnapshot;
use crate::connection_manager::BindingCatalogRevision;
use crate::connection_manager::McpConnectionSet;
use crate::connection_manager::PreviousMcpConnections;
use crate::connection_pool::McpConnectionPool;
use crate::elicitation::ElicitationLifecycle;
use crate::elicitation::ElicitationRequestRouter;
use crate::elicitation::ElicitationReviewerHandle;
use crate::event_stream::McpEventStreamOpener;
use crate::mcp::CODEX_APPS_MCP_SERVER_NAME;
use crate::resource_client::McpResourceServerCacheKey;
use crate::resource_origin::ResourceOrigins;
use crate::resource_origin::read_for_origin;
use crate::server::EffectiveMcpServer;
use crate::tool_catalog_cache::McpToolCatalogCache;
use crate::tools::ToolInfo;

/// Controls when one task starts its eligible MCP servers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpStartupPolicy {
    /// Start configured servers when their task's MCP runtime is published.
    Eager,
    /// Start eagerly but leave retry decisions to the caller of a one-shot Apps refresh.
    EagerWithoutAppsReconnect,
    /// Defer cached stdio servers unless startup requires their live connection.
    DeferCachedStdio,
    /// Allow cached tools to satisfy startup for any eligible transport, including required servers.
    DeferCachedServers,
    /// Restart only transiently rejected HTTP handshakes on the current runtime.
    RetryFailedHttp,
}

/// Startup behavior for a host-requested MCP tool call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum McpToolStartup {
    Wait,
    SkipDormantReplCleanup,
}

/// A host-requested tool result and its identity in the published MCP catalog.
pub struct McpToolCallResult {
    pub result: CallToolResult,
    /// None when the cached catalog is missing, changed, or has no entry for the tool.
    /// This is not MCP wire metadata.
    pub source_tool_namespace: Option<String>,
}

/// Configuration and owning-thread state needed to materialize an MCP runtime.
#[derive(Clone)]
pub struct McpRuntimeInput {
    /// Policy source captured with the configuration and connections in this publication.
    pub network_policy_metadata: Option<Arc<dyn crate::NetworkPolicyMetadataProvider>>,
    pub startup_policy: McpStartupPolicy,
    pub config: Arc<McpConfig>,
    pub plugins_available: bool,
    pub ready_selected_capability_roots: Vec<SelectedCapabilityRoot>,
    pub mcp_servers: HashMap<McpServerKey, EffectiveMcpServer>,
    pub submit_id: String,
    /// Unbounded sources receive abandonment notifications; bounded sources retain request-only behavior.
    pub tx_event: Option<Sender<Event>>,
    pub startup_cancellation_token: CancellationToken,
    pub runtime_context: McpRuntimeContext,
    pub codex_apps_tools_cache: ConnectorRuntimeManager<ToolInfo>,
    pub tool_catalog_cache: McpToolCatalogCache,
    pub codex_apps_tools_cache_key: ConnectorRuntimeContextKey,
    pub client_mcp_extensions: ClientMcpExtensions,
    pub auth: Option<CodexAuth>,
    pub auth_manager: Option<Arc<AuthManager>>,
    pub runtime_auth: Option<(
        codex_runtime_agent_instance::RuntimeAuthSlot,
        codex_features::RuntimeAuthMode,
    )>,
    pub elicitation_reviewer: Option<ElicitationReviewerHandle>,
    pub elicitation_lifecycle: Option<ElicitationLifecycle>,
}

/// Owns all mutable MCP state for one Codex thread.
///
/// Publication replaces the latest state atomically. Existing bindings retain
/// their exact connections and configuration for as long as they are needed.
pub struct McpRuntime {
    current: ArcSwap<PublishedMcpRuntime>,
    // This mutex is held only through synchronous publication, never network I/O or call drain.
    catalog_publication: Mutex<u64>,
    // Old bindings keep leases alive after publication; cancellation alone does not release them.
    superseded_connections: Mutex<Vec<Weak<McpConnectionSet>>>,
    event_stream_cancellation: Mutex<EventStreamCancellation>,
    reconnect_pending: AtomicBool,
    resource_cache_generation: AtomicU64,
    elicitation_router: ElicitationRequestRouter,
    resource_origins: Mutex<ResourceOrigins>,
    ema_auth: OnceLock<crate::ema_auth::EmaAuthContext>,
}

struct EventStreamCancellation {
    event_server_available: bool,
    cancel_event_streams_on_server_removal: watch::Sender<()>,
    retained_subscription_cancellation: Option<watch::Sender<()>>,
}

struct PublishedMcpRuntime {
    startup_input: Option<Arc<McpRuntimeInput>>,
    connections: Arc<McpConnectionSet>,
    config: Option<Arc<McpConfig>>,
    auth: Option<CodexAuth>,
    auth_token: Option<String>,
    auth_manager: Option<Arc<AuthManager>>,
    auth_owner: Option<AuthOwner>,
    auth_generation: Arc<()>,
    plugins_available: bool,
    ready_selected_capability_roots: Vec<SelectedCapabilityRoot>,
    environment_selections: Arc<[TurnEnvironmentSelection]>,
    ready_environments: HashMap<String, Arc<Environment>>,
    cached_binding: Mutex<Option<CachedMcpBinding>>,
}

/// The account that owns a private helper across credential refreshes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AuthOwner {
    generation: u64,
    is_fedramp: bool,
}

impl AuthOwner {
    fn capture(auth: Option<&CodexAuth>, manager: Option<&AuthManager>) -> Option<Self> {
        let auth = auth?;
        Some(Self {
            generation: manager?.auth_change_state_for(auth)?.owner_generation,
            is_fedramp: auth.is_fedramp_account(),
        })
    }
}

fn ensure_host_owned_apps_registration(
    current: &PublishedMcpRuntime,
    server: &str,
) -> anyhow::Result<()> {
    if !current
        .config
        .as_ref()
        .and_then(|config| config.mcp_server_catalog.server_by_name(server))
        .is_some_and(|registration| {
            registration
                .source()
                .is_host_owned_apps(server, registration.config())
        })
    {
        anyhow::bail!("MCP server '{server}' is not registered by the hosted runtime");
    }
    Ok(())
}

impl PublishedMcpRuntime {
    fn environments_match(
        &self,
        selections: &[TurnEnvironmentSelection],
        ready_environments: &HashMap<String, Arc<Environment>>,
    ) -> bool {
        self.config.is_some()
            && self.environment_selections.as_ref() == selections
            && self.ready_environments.len() == ready_environments.len()
            && ready_environments.iter().all(|(id, environment)| {
                self.ready_environments
                    .get(id)
                    .is_some_and(|published| Arc::ptr_eq(published, environment))
            })
    }

    // Shared by dirty detection and cache-key publication so their auth rules agree.
    fn auth_matches(&self, auth: Option<&CodexAuth>) -> bool {
        match (self.auth.as_ref(), auth) {
            (Some(previous), Some(latest)) => {
                previous == latest
                    && previous.get_account_id() == latest.get_account_id()
                    && previous.get_chatgpt_user_id() == latest.get_chatgpt_user_id()
                    && previous.is_fedramp_account() == latest.is_fedramp_account()
                    && self.auth_token == latest.get_token().ok()
            }
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }
}

struct CachedMcpBinding {
    model: Option<String>,
    catalog_revisions: HashMap<McpServerKey, BindingCatalogRevision>,
    // Keep descriptions between turns. Only live callers retain execution handles.
    catalog: Arc<McpBindingCatalog>,
    binding: Weak<McpBinding>,
}

struct McpReconnectGuard<'a> {
    pending: &'a AtomicBool,
    claimed: bool,
}

impl Drop for McpReconnectGuard<'_> {
    fn drop(&mut self) {
        if self.claimed {
            self.pending.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone)]
pub(crate) struct McpPublicationGate {
    published: Option<watch::Receiver<bool>>,
}

impl McpPublicationGate {
    fn pending() -> (watch::Sender<bool>, Self) {
        let (publish, published) = watch::channel(false);
        (
            publish,
            Self {
                published: Some(published),
            },
        )
    }

    pub(crate) fn already_published() -> Self {
        Self { published: None }
    }

    pub(crate) async fn wait(mut self) -> bool {
        let Some(published) = self.published.as_mut() else {
            return true;
        };
        loop {
            if *published.borrow() {
                return true;
            }
            if published.changed().await.is_err() {
                return false;
            }
        }
    }
}

impl McpRuntime {
    /// Supersede pending fetches as soon as Core requests a configuration change.
    pub fn invalidate_apps_tool_refresh(&self) {
        let mut generation = self
            .catalog_publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *generation = generation.wrapping_add(1);
    }

    /// Creates a runtime with no configured servers.
    ///
    /// This is useful while constructing a thread that must publish a stable
    /// runtime handle before its full MCP inputs are available.
    pub fn empty(prefix_mcp_tool_names: bool) -> Self {
        Self {
            current: ArcSwap::from_pointee(PublishedMcpRuntime {
                startup_input: None,
                connections: Arc::new(McpConnectionSet::empty(prefix_mcp_tool_names)),
                config: None,
                auth: None,
                auth_token: None,
                auth_manager: None,
                auth_owner: None,
                auth_generation: Arc::new(()),
                plugins_available: false,
                ready_selected_capability_roots: Vec::new(),
                environment_selections: Arc::default(),
                ready_environments: HashMap::new(),
                cached_binding: Mutex::new(None),
            }),
            catalog_publication: Mutex::new(0),
            superseded_connections: Mutex::default(),
            event_stream_cancellation: Mutex::new(EventStreamCancellation {
                event_server_available: false,
                cancel_event_streams_on_server_removal: watch::channel(()).0,
                retained_subscription_cancellation: None,
            }),
            reconnect_pending: AtomicBool::new(false),
            resource_cache_generation: AtomicU64::new(0),
            elicitation_router: ElicitationRequestRouter::default(),
            resource_origins: Mutex::default(),
            ema_auth: OnceLock::new(),
        }
    }

    /// Updates this thread's bounded resource provenance from a live or restored event.
    pub fn observe_event(&self, event: &EventMsg) {
        if !matches!(
            event,
            EventMsg::TurnStarted(_)
                | EventMsg::ItemCompleted(_)
                | EventMsg::McpToolCallEnd(_)
                | EventMsg::ThreadRolledBack(_)
        ) {
            return;
        }
        self.resource_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(event);
    }

    /// Captures bounded widget provenance for the next compaction checkpoint.
    pub fn resource_origin_checkpoint(&self) -> Option<McpResourceOriginCheckpoint> {
        self.resource_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .checkpoint()
    }

    /// Restores widget provenance retained by a compaction checkpoint.
    pub fn restore_resource_origin_checkpoint(&self, checkpoint: &McpResourceOriginCheckpoint) {
        self.resource_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .restore_checkpoint(checkpoint);
    }

    /// Expose only the originating call ID to the model, keeping account details private.
    pub fn annotate_resource_links(&self, call_id: &str, result: &mut CallToolResult) {
        self.resource_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .annotate_links(call_id, &mut result.content);
    }

    /// A missing or expired link must never fall back to a different account.
    pub async fn read_resource_link(
        &self,
        thread_id: ThreadId,
        call_id: &str,
        params: ReadResourceRequestParams,
    ) -> anyhow::Result<ReadResourceResult> {
        let origin = self
            .resource_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_link(call_id, &params.uri)?
            .clone();
        let binding = self.current_apps_binding().await?;
        read_for_origin(&origin, &binding, thread_id, params).await
    }

    /// Reads a widget through the current binding of the app tool that produced it.
    pub async fn read_resource_for_call(
        &self,
        thread_id: ThreadId,
        call_id: &str,
        params: ReadResourceRequestParams,
    ) -> anyhow::Result<ReadResourceResult> {
        let origin = self
            .resource_origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_widget(call_id)?;
        let binding = self.current_apps_binding().await?;
        read_for_origin(&origin, &binding, thread_id, params).await
    }

    async fn current_apps_binding(&self) -> anyhow::Result<Arc<McpBinding>> {
        self.current_binding_for_call(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
            .await
            .ok_or_else(|| anyhow::anyhow!("codex_apps MCP server is unavailable"))
    }

    pub async fn new(input: McpRuntimeInput) -> Self {
        let runtime = Self::empty(input.config.prefix_mcp_tool_names);
        runtime.replace(input).await;
        runtime
    }

    /// Reconciles configured servers and publishes their immutable runtime snapshot.
    pub async fn replace(&self, input: McpRuntimeInput) {
        let mut reconnect = McpReconnectGuard {
            pending: &self.reconnect_pending,
            claimed: self.reconnect_pending.swap(false, Ordering::AcqRel),
        };
        self.publish(input, /*reuse_previous*/ !reconnect.claimed)
            .await;
        reconnect.claimed = false;
    }

    /// Starts fresh connections and returns their complete, refreshed Apps catalog.
    pub async fn replace_fresh(&self, input: McpRuntimeInput) -> anyhow::Result<Vec<ToolInfo>> {
        self.publish(input, /*reuse_previous*/ false).await;
        self.latest_hard_refresh_codex_apps_tools_cache().await
    }

    /// Revoke a removed thread's EMA access before releasing the registry lock.
    pub fn revoke_ema(&self) {
        if let Some(Ok(auth)) = self.ema_auth.get() {
            auth.authority.revoke();
        }
    }

    /// Drain EMA responses after its configuration binding has been revoked.
    pub async fn quiesce_ema(&self) {
        if let Some(Ok(auth)) = self.ema_auth.get() {
            auth.authority.revoke();
            auth.authority.quiesce().await;
        }
    }

    /// Called under the host's refresh permit before the first model binding of a turn.
    pub async fn retry_failed_http_startups(&self) {
        let current = self.current.load_full();
        if let Some(input) = &current.startup_input
            && current.connections.has_due_http_retry()
        {
            let mut input = input.as_ref().clone();
            input.startup_policy = McpStartupPolicy::RetryFailedHttp;
            self.publish(input, /*reuse_previous*/ true).await;
        }
    }

    async fn publish(&self, input: McpRuntimeInput, reuse_previous: bool) {
        // Also cover callers which replace the runtime without Core's dirty-state machinery.
        self.invalidate_apps_tool_refresh();
        let current = self.current.load_full();
        let retain_ema = current.config.is_some();
        let ema_auth = (input.config.xaa_enabled
            && input.mcp_servers.values().any(|server| {
                server.config().enabled
                    && matches!(server.config().auth, codex_config::McpServerAuth::EmaAuth)
            }))
        .then(|| {
            self.ema_auth
                .get_or_init(|| {
                    crate::ema_auth::EmaAuth::new(
                        Arc::clone(&input.config),
                        input.auth.as_ref(),
                        input.auth_manager.as_ref(),
                    )
                    .map_err(Into::into)
                })
                .clone()
        });
        let (publish, publication_gate) = McpPublicationGate::pending();
        let config = Arc::clone(&input.config);
        let auth = input.auth.clone();
        let auth_manager = input.auth_manager.clone();
        let auth_token = auth.as_ref().and_then(|auth| auth.get_token().ok());
        if !reuse_previous {
            current.connections.retire_shared_connections();
        }
        let auth_matches = current.auth_matches(auth.as_ref());
        let auth_owner = AuthOwner::capture(auth.as_ref(), auth_manager.as_deref());
        let same_owner = match (current.auth_owner, auth_owner) {
            (Some(previous), Some(next)) => {
                previous == next
                    && current
                        .auth_manager
                        .as_ref()
                        .zip(auth_manager.as_ref())
                        .is_some_and(|(previous, next)| Arc::ptr_eq(previous, next))
            }
            (None, None) => auth_matches,
            _ => false,
        };
        let auth_generation = if auth_matches {
            Arc::clone(&current.auth_generation)
        } else {
            Arc::new(())
        };
        let plugins_available = input.plugins_available;
        let ready_selected_capability_roots = input.ready_selected_capability_roots.clone();
        let environment_selections = Arc::clone(&input.runtime_context.environment_selections);
        let ready_environments = input.runtime_context.ready_environments.clone();
        let startup_input = if input.startup_policy == McpStartupPolicy::RetryFailedHttp {
            current.startup_input.clone()
        } else {
            Some(Arc::new(input.clone()))
        };
        // Keep MCP startup state out of the caller's nested session-initialization future.
        let connections = Arc::new(
            Box::pin(McpConnectionSet::new(
                ema_auth,
                retain_ema.then_some(current.connections.as_ref()),
                reuse_previous.then_some(PreviousMcpConnections {
                    connections: &current.connections,
                    same_owner,
                }),
                publication_gate,
                input,
                self.elicitation_router.clone(),
            ))
            .await,
        );
        let hosted_event_server_retained = connections.contains_server(CODEX_APPS_MCP_SERVER_NAME)
            && config
                .mcp_server_catalog
                .server(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
                .is_some_and(|registration| {
                    registration
                        .source()
                        .is_host_owned_apps(CODEX_APPS_MCP_SERVER_NAME, registration.config())
                });
        let mut cancellation = self
            .event_stream_cancellation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut superseded = self
                .superseded_connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            superseded.retain(|connections| connections.strong_count() > 0);
            superseded.push(Arc::downgrade(&current.connections));
        }
        let publication = self
            .catalog_publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.ema_auth.get().is_some() {
            self.current
                .load()
                .connections
                .revoke_retired_ema(&connections);
        }
        self.current.store(Arc::new(PublishedMcpRuntime {
            startup_input,
            connections,
            config: Some(config),
            auth,
            auth_token,
            auth_manager,
            auth_owner,
            auth_generation,
            plugins_available,
            ready_selected_capability_roots,
            environment_selections,
            ready_environments,
            cached_binding: Mutex::new(None),
        }));
        drop(publication);
        let _ = publish.send(true);
        cancellation.event_server_available = hosted_event_server_retained;
        if !hosted_event_server_retained {
            cancellation
                .cancel_event_streams_on_server_removal
                .send_replace(());
            if let Some(retained) = &cancellation.retained_subscription_cancellation {
                retained.send_replace(());
            }
        }
    }

    /// Ensures the next refresh creates fresh connections for every configured server.
    pub fn reconnect_on_next_refresh(&self) {
        self.reconnect_pending.store(true, Ordering::Release);
    }

    /// Invalidates resource catalogs and contents even when connections can be reused.
    pub fn invalidate_resource_caches(&self) {
        self.resource_cache_generation
            .fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn resource_cache_key(&self, server: &str) -> Option<McpResourceServerCacheKey> {
        let generation = self.resource_cache_generation.load(Ordering::Acquire);
        self.latest_connections()
            .resource_cache_key(server, generation)
    }

    /// Captures the latest published configuration and live client handles.
    pub async fn current_binding(&self) -> Option<Arc<McpBinding>> {
        self.current_binding_with_requirements(/*model*/ None, &[], &[], &HashSet::new())
            .await
    }

    /// Captures one runtime, waiting for explicitly required servers and selected plugins.
    /// Names come from mentions and skill requirements; keys identify exact servers after OAuth recovery.
    /// Resolve names here so they refer to the same runtime that the binding captures.
    /// Plugin IDs are resolved by the captured connection set, even if a refresh publishes later.
    pub async fn current_binding_with_requirements(
        &self,
        model: Option<&str>,
        required_server_names: &[String],
        required_server_keys: &[McpServerKey],
        required_plugins: &HashSet<String>,
    ) -> Option<Arc<McpBinding>> {
        let current = self.current.load_full();
        let required_servers = required_server_names
            .iter()
            .filter_map(|name| current.connections.resolve_server_name(name))
            .chain(required_server_keys)
            .cloned()
            .collect::<Vec<_>>();
        current.connections.record_startup_readiness(
            "model_binding",
            &required_servers,
            required_plugins,
        );
        Self::binding_from_published_runtime(current, model, &required_servers, required_plugins)
            .await
    }

    #[tracing::instrument(
        name = "mcp.binding.capture",
        skip_all,
        fields(cache_hit, catalog_reused)
    )]
    async fn binding_from_published_runtime(
        current: Arc<PublishedMcpRuntime>,
        model: Option<&str>,
        required_servers: &[McpServerKey],
        required_plugins: &HashSet<String>,
    ) -> Option<Arc<McpBinding>> {
        let config = Arc::clone(current.config.as_ref()?);
        let stable_catalog_revisions = current
            .connections
            .stable_catalog_revisions(required_servers, required_plugins)
            .await;
        let mut catalog = None;
        if let Some(catalog_revisions) = &stable_catalog_revisions {
            let cached = tracing::info_span!("mcp.binding.cache_lock_wait").in_scope(|| {
                current
                    .cached_binding
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            if let Some(cached) = cached.as_ref()
                && &cached.catalog_revisions == catalog_revisions
                && cached.model.as_deref() == model
            {
                if let Some(binding) = cached.binding.upgrade() {
                    tracing::Span::current().record("cache_hit", true);
                    return Some(binding);
                }
                catalog = Some(Arc::clone(&cached.catalog));
            }
        }

        let binding = if let (Some(catalog), Some(revisions)) = (catalog, &stable_catalog_revisions)
            && let Some(binding) = current
                .connections
                .rebind_catalog(
                    catalog,
                    revisions,
                    &config,
                    current.plugins_available,
                    required_servers,
                    required_plugins,
                )
                .await
        {
            tracing::Span::current().record("cache_hit", true);
            tracing::Span::current().record("catalog_reused", true);
            binding
        } else {
            tracing::Span::current().record("cache_hit", false);
            // Keep the instrumented catalog fan-out out of callers' future layouts.
            let (binding, cacheable) = Box::pin(current.connections.capture_binding_for_model(
                model,
                config,
                current.plugins_available,
                required_servers,
                required_plugins,
            ))
            .await;
            // A fresh capture can serve this step even if it cannot be cached.
            if !cacheable
                || stable_catalog_revisions.is_none()
                || current
                    .connections
                    .stable_catalog_revisions(required_servers, required_plugins)
                    .await
                    != stable_catalog_revisions
            {
                return Some(Arc::new(binding));
            }
            binding
        };
        let binding = Arc::new(binding);
        if let Some(catalog_revisions) = stable_catalog_revisions {
            let mut cached = current
                .cached_binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = cached.as_ref()
                && cached.catalog_revisions == catalog_revisions
                && cached.model.as_deref() == model
                && let Some(binding) = cached.binding.upgrade()
            {
                return Some(binding);
            }
            *cached = Some(CachedMcpBinding {
                model: model.map(str::to_owned),
                catalog_revisions,
                catalog: Arc::clone(&binding.catalog),
                binding: Arc::downgrade(&binding),
            });
        }
        Some(binding)
    }

    /// Returns whether the published snapshot still belongs to the current credentials.
    pub fn current_auth_matches(&self, auth: Option<&CodexAuth>) -> bool {
        let current = self.current.load();
        current.auth_matches(auth) && !current.connections.needs_request_auth_refresh()
    }

    pub(crate) fn auth_cache_key_for_server(
        &self,
        server: &str,
    ) -> crate::McpResourceClientAuthKey {
        let current = self.current.load();
        crate::McpResourceClientAuthKey {
            generation: Arc::clone(&current.auth_generation),
            server: server.to_string(),
            available: current.connections.contains_server(server),
        }
    }

    /// Detects newly saved credentials for servers whose startup failed authentication.
    pub async fn updated_oauth_credentials_after_auth_failure(&self) -> Vec<McpServerKey> {
        let current = self.current.load_full();
        let Some(config) = current.config.as_ref() else {
            return Vec::new();
        };
        current
            .connections
            .updated_oauth_credentials_after_auth_failure(config)
            .await
    }

    /// Checks for completed startup failures eligible for retry without polling any client.
    pub fn has_failed_startup_for_retry(&self) -> bool {
        self.current
            .load()
            .connections
            .has_failed_startup_for_retry()
    }

    /// Checks the current generation before retrying servers detected outside the refresh gate.
    pub async fn has_authentication_failed_servers(&self, server_names: &[McpServerKey]) -> bool {
        !self
            .current
            .load_full()
            .connections
            .authentication_failed_servers(|name| server_names.contains(name))
            .await
            .is_empty()
    }

    /// Wait outside catalog preparation when Apps can already serve resources
    /// but its first inventory is still needed to build the model's tools.
    pub async fn wait_for_initial_apps_inventory(&self) {
        let pending = self
            .latest_host_owned_codex_apps_connections()
            .ok()
            .and_then(|connections| connections.begin_apps_inventory_wait());
        // A persisted catalog can still become available while the first client connects.
        if let Some(client) = pending
            && client.cached_tools_or(/*fallback*/ None).await.is_none()
        {
            let _ = client.client.await;
        }
    }

    /// Waits for the selected server without capturing an execution binding.
    pub async fn wait_for_server_startup(&self, server: &McpServerKey) {
        self.current
            .load_full()
            .connections
            .wait_for_server_startup(server)
            .await;
    }

    /// Prepares one advertised tool against this publication's current client and policy.
    /// Its model-visible name stays fixed while execution metadata comes from the live catalog.
    /// A failed connection returns its startup error even if the cache advertised the tool.
    pub async fn prepare_call(
        &self,
        advertised_tool: &ToolInfo,
    ) -> anyhow::Result<PreparedMcpCall> {
        let current = self.current.load_full();
        let config = current
            .config
            .as_ref()
            .ok_or_else(|| advertised_tool.unavailable_to_model_error())?;
        current
            .connections
            .prepare_call_for_tool(Arc::clone(config), advertised_tool)
            .await
    }

    /// Prepares one host-owned App hook from its client's current catalog, including hidden tools.
    /// Callable names are normalized for this call without capturing the model's global binding.
    /// Callers must validate connector identity and current approval policy before dispatch.
    pub async fn prepare_app_hook_call(&self, tool: &str) -> anyhow::Result<PreparedMcpCall> {
        let current = self.current.load_full();
        ensure_host_owned_apps_registration(&current, CODEX_APPS_MCP_SERVER_NAME)?;
        let config = current
            .config
            .as_ref()
            .context("Apps runtime is unavailable")?;
        current
            .connections
            .prepare_app_hook_call(Arc::clone(config), tool)
            .await
    }

    /// Captures the current runtime after its selected server has finished startup.
    pub async fn current_binding_for_call(&self, server: &McpServerKey) -> Option<Arc<McpBinding>> {
        let current = self.current.load_full();
        current.config.as_ref()?;
        if !current.connections.wait_for_server_startup(server).await {
            return None;
        }
        Self::binding_from_published_runtime(
            current,
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
    }

    /// Returns the latest published configuration without waiting for clients.
    pub fn current_config(&self) -> Option<Arc<McpConfig>> {
        self.current.load().config.clone()
    }

    pub fn current_ready_selected_capability_roots(&self) -> Vec<SelectedCapabilityRoot> {
        self.current.load().ready_selected_capability_roots.clone()
    }

    /// Whether this publication uses the same selections and pinned executor handles.
    pub fn current_environments_match(
        &self,
        selections: &[TurnEnvironmentSelection],
        ready_environments: &HashMap<String, Arc<Environment>>,
    ) -> bool {
        self.current
            .load()
            .environments_match(selections, ready_environments)
    }

    pub fn enable_full_access_form_input(&self) {
        self.elicitation_router.enable_full_access_form_input();
    }

    pub async fn resolve_elicitation(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> anyhow::Result<()> {
        self.elicitation_router
            .resolve(server_name, id, response)
            .await
    }

    pub async fn latest_hard_refresh_codex_apps_tools_cache(
        &self,
    ) -> anyhow::Result<Vec<ToolInfo>> {
        self.latest_connections()
            .refresh_codex_apps_tools_for_discovery()
            .await
    }

    /// Capture before refreshing Core's MCP projection; retry preparation if refresh invalidates it.
    /// Check again at dispatch so an old binding cannot bypass newer App policy.
    pub fn capture_app_hook_admission(&self) -> impl Fn() -> anyhow::Result<()> + Send + Sync {
        let (generation, current) = {
            let generation = self
                .catalog_publication
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (*generation, self.current.load_full())
        };
        let auth_changes = current.auth_manager.as_ref().map(|manager| {
            let mut changes = manager.auth_change_state_receiver();
            if !current.auth_matches(manager.auth_cached().as_ref()) {
                changes.mark_changed();
            }
            changes
        });
        move || {
            let publication = self
                .catalog_publication
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _auth = auth_changes
                .as_ref()
                .map(tokio::sync::watch::Receiver::borrow);
            anyhow::ensure!(
                *publication == generation
                    && Arc::ptr_eq(&self.current.load(), &current)
                    && auth_changes
                        .as_ref()
                        .is_none_or(|changes| matches!(changes.has_changed(), Ok(false))),
                "App hook policy changed before dispatch"
            );
            Ok(())
        }
    }

    /// Captures the current Apps client under Core's session permit.
    /// Await the returned fetch after releasing the permit. A stale result is skipped.
    pub fn capture_apps_tool_refresh(
        &self,
    ) -> impl Future<Output = anyhow::Result<Option<CodexAppsToolSnapshot>>> + Send {
        let (generation, current) = {
            let generation = self
                .catalog_publication
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (*generation, self.current.load_full())
        };
        let auth_changes = current.auth_manager.as_ref().map(|manager| {
            let mut changes = manager.auth_change_state_receiver();
            // Subscribe before reading auth to catch changes during capture.
            if !current.auth_matches(manager.auth_cached().as_ref()) {
                changes.mark_changed();
            }
            changes
        });
        async move {
            let validate = || {
                let publication = self
                    .catalog_publication
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Hold the watch read guard through publication. Auth writers take cache then watch.
                let auth = auth_changes.as_ref().map(watch::Receiver::borrow);
                (*publication == generation
                    && Arc::ptr_eq(&self.current.load(), &current)
                    && auth_changes
                        .as_ref()
                        .is_none_or(|changes| matches!(changes.has_changed(), Ok(false))))
                .then_some((publication, auth))
            };
            let config = current
                .config
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("MCP runtime is not configured"))?;
            let snapshot = current
                .connections
                .refresh_codex_apps_client_catalog(config, validate)
                .await?;
            Ok(snapshot.filter(|_| validate().is_some()))
        }
    }

    /// Returns tools from this thread’s ready, unshared Apps MCP client.
    /// Returns an empty list if the client is absent, still starting, or uses
    /// a shared catalog. Does not start or wait for discovery.
    pub async fn apps_tools_from_mcp_client(&self) -> Vec<ToolInfo> {
        self.latest_connections().apps_tools_from_mcp_client().await
    }

    /// Lists the latest known tools for non-model discovery surfaces.
    ///
    /// Unlike [`Self::current_binding`], this may return cached tools while their
    /// client reconnects because callers only inspect tool metadata.
    pub async fn latest_list_all_tools(&self) -> Vec<ToolInfo> {
        self.latest_connections().list_all_tools().await
    }

    pub async fn latest_read_resource(
        &self,
        server: &str,
        environment_id: Option<&str>,
        params: ReadResourceRequestParams,
    ) -> anyhow::Result<ReadResourceResult> {
        let current = self.current.load_full();
        let key = current
            .config
            .as_ref()
            .map(|config| {
                config
                    .mcp_server_catalog
                    .resolve_server_key(server, environment_id)
            })
            .ok_or_else(|| anyhow::anyhow!("unknown MCP server '{server}'"))?;
        current.connections.read_resource(&key, params).await
    }

    pub async fn latest_call_tool_without_attribution(
        &self,
        server: &str,
        environment_id: Option<&str>,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
    ) -> anyhow::Result<CallToolResult> {
        let current = self.current.load_full();
        let server_key = current
            .config
            .as_ref()
            .map(|config| {
                config
                    .mcp_server_catalog
                    .resolve_server_key(server, environment_id)
            })
            .ok_or_else(|| anyhow::anyhow!("unknown MCP server '{server}'"))?;
        current.connections.validate_tool_call(&server_key, tool)?;
        current
            .connections
            .wait_for_server_startup(&server_key)
            .await;
        current
            .connections
            .call_tool(
                &server_key,
                tool,
                arguments,
                meta,
                /*requested_timeout*/ None,
                /*wait_for_server*/ true,
            )
            .await
    }

    /// Calls a tool for the host, retaining attribution while its catalogs stay unchanged.
    /// Capture a binding after the selected server starts. Missing or changed catalogs leave
    /// the namespace unknown.
    #[allow(clippy::too_many_arguments)]
    pub async fn latest_call_tool(
        &self,
        server: &str,
        tool: &str,
        environment_id: Option<&str>,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        requested_timeout: Option<Duration>,
        startup: McpToolStartup,
    ) -> anyhow::Result<McpToolCallResult> {
        let current = self.current.load_full();
        let server_key =
            current
                .connections
                .resolve_tool_call_server(server, tool, environment_id)?;
        if startup == McpToolStartup::SkipDormantReplCleanup
            && current.connections.is_dormant_private_stdio(server_key)
        {
            return Ok(McpToolCallResult {
                result: CallToolResult {
                    content: Vec::new(),
                    structured_content: None,
                    is_error: None,
                    meta: None,
                },
                source_tool_namespace: None,
            });
        }
        let attribution = if current
            .connections
            .wait_for_server_startup(server_key)
            .await
            && let Some(revisions) = current
                .connections
                .stable_catalog_revisions(
                    /*required_servers*/ &[],
                    /*required_plugins*/ &HashSet::new(),
                )
                .await
        {
            Self::binding_from_published_runtime(
                Arc::clone(&current),
                /*model*/ None,
                /*required_servers*/ &[],
                /*required_plugins*/ &HashSet::new(),
            )
            .await
            .map(|binding| (revisions, binding))
        } else {
            current
                .cached_binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|cached| {
                    Some((cached.catalog_revisions.clone(), cached.binding.upgrade()?))
                })
        };
        let result = current
            .connections
            .call_tool(
                server_key,
                tool,
                arguments,
                meta,
                requested_timeout,
                /*wait_for_server*/ true,
            )
            .await?;
        // Host calls use live connections, unlike model calls pinned to a binding.
        // Check after dispatch so a refresh before or during the call invalidates attribution.
        // Revisions include client identity and increase on catalog changes. Reading them
        // does not start servers or refresh catalogs; all catalogs matter for name collisions.
        let namespace = if let Some((revisions, binding)) = attribution
            && current
                .connections
                .stable_catalog_revisions(
                    /*required_servers*/ &[],
                    /*required_plugins*/ &HashSet::new(),
                )
                .await
                .as_ref()
                == Some(&revisions)
        {
            binding
                .tool_info(server_key, tool)
                .map(|info| info.callable_namespace.clone())
        } else {
            None
        };
        Ok(McpToolCallResult {
            result,
            source_tool_namespace: namespace,
        })
    }

    pub async fn latest_wait_for_server_ready(&self, server: &str, timeout: Duration) -> bool {
        let current = self.current.load_full();
        let Some(server_key) = current.connections.resolve_server_name(server) else {
            return false;
        };
        current
            .connections
            .wait_for_server_ready(server_key, timeout)
            .await
    }

    pub async fn validate_required_servers(&self) -> anyhow::Result<()> {
        self.latest_connections().validate_required_servers().await
    }

    pub fn cancel_startup(&self) {
        self.current.load().connections.cancel_startup();
    }

    /// Observes matching published registrations without starting or reconnecting servers.
    pub async fn connection_statuses(
        &self,
        config: &McpConfig,
    ) -> std::collections::HashMap<McpServerKey, codex_protocol::mcp::McpServerConnectionStatus>
    {
        let current = self.current.load_full();
        let Some(published_config) = current.config.as_ref() else {
            return HashMap::new();
        };
        let mut statuses = current.connections.connection_statuses().await;
        statuses.retain(|name, _| {
            published_config
                .mcp_server_catalog
                .server(name)
                .is_some_and(|server| config.mcp_server_catalog.server(name) == Some(server))
        });
        statuses
    }

    pub(crate) fn latest_connections(&self) -> Arc<McpConnectionSet> {
        Arc::clone(&self.current.load().connections)
    }

    pub(crate) fn latest_host_owned_codex_apps_connections(
        &self,
    ) -> anyhow::Result<Arc<McpConnectionSet>> {
        let current = self.current.load();
        ensure_host_owned_apps_registration(&current, CODEX_APPS_MCP_SERVER_NAME)?;
        Ok(Arc::clone(&current.connections))
    }

    pub(crate) fn latest_connections_for_event_server(
        &self,
        server: &str,
    ) -> anyhow::Result<(Arc<McpConnectionSet>, watch::Receiver<()>)> {
        let cancellation = self
            .event_stream_cancellation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cancel_event_streams_on_server_removal = cancellation
            .cancel_event_streams_on_server_removal
            .subscribe();
        let current = self.current.load();
        if server == CODEX_APPS_MCP_SERVER_NAME {
            ensure_host_owned_apps_registration(&current, server)?;
        }
        Ok((
            Arc::clone(&current.connections),
            cancel_event_streams_on_server_removal,
        ))
    }

    pub(crate) fn event_stream_opener(&self) -> anyhow::Result<McpEventStreamOpener> {
        let cancellation = self
            .event_stream_cancellation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let connection = self
            .current
            .load()
            .connections
            .event_stream_connection
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Event subscriptions are unavailable for this task"))?;
        let cancel_event_streams_on_server_removal = cancellation
            .retained_subscription_cancellation
            .as_ref()
            .unwrap_or(&cancellation.cancel_event_streams_on_server_removal)
            .clone();
        Ok(McpEventStreamOpener {
            connection,
            cancellation_receiver: cancel_event_streams_on_server_removal.subscribe(),
            cancel_event_streams_on_server_removal,
        })
    }

    pub(crate) fn forward_event_server_removals_to(&self, retained: watch::Sender<()>) {
        let mut cancellation = self
            .event_stream_cancellation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cancellation.event_server_available {
            retained.send_replace(());
        }
        cancellation.retained_subscription_cancellation = Some(retained);
    }

    pub async fn shutdown(&self) {
        self.elicitation_router.close().await;
        let superseded = std::mem::take(
            &mut *self
                .superseded_connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let current = self.latest_connections();
        // Keep every publication's cleanup alive if the caller is interrupted.
        let shutdown = tokio::spawn(async move {
            for connections in superseded
                .into_iter()
                .filter_map(|connections| connections.upgrade())
            {
                connections.shutdown_shared_connections().await;
            }
            current.shutdown().await;
        });
        if let Err(error) = shutdown.await {
            warn!("MCP runtime shutdown task failed: {error}");
        }
    }
}

/// Runtime context used when resolving per-server MCP environments.
///
/// `McpConfig` describes what servers exist. This value carries the canonical
/// environment registry, captured thread selections, and the host-local cwd used by MCP processes.
#[derive(Clone)]
pub struct McpRuntimeContext {
    /// Hint for the initial hosted Apps listing. The sampling step can override it.
    pub apps_discovery_model: Option<String>,
    pub(crate) connection_pool: Option<McpConnectionPool>,
    environment_manager: Arc<EnvironmentManager>,
    environment_selections: Arc<[TurnEnvironmentSelection]>,
    ready_environments: HashMap<String, Arc<Environment>>,
    local_process_cwd: PathBuf,
    local_http_client: Arc<dyn HttpClient>,
}

/// Applies the local HTTP headers helper configured for an MCP server.
///
/// Callers retain ownership of selecting the underlying HTTP transport. This
/// function centralizes the helper-specific policy checks and decoration used
/// by both MCP runtime startup and standalone OAuth login.
pub fn apply_http_headers_helper(
    client: Arc<dyn HttpClient>,
    config: &codex_config::McpServerConfig,
    local_process_cwd: PathBuf,
) -> Result<Arc<dyn HttpClient>, String> {
    apply_http_headers_helper_at(client, config, local_process_cwd, /*wire_url*/ None)
}

pub(crate) fn apply_http_headers_helper_at(
    client: Arc<dyn HttpClient>,
    config: &codex_config::McpServerConfig,
    local_process_cwd: PathBuf,
    wire_url: Option<&str>,
) -> Result<Arc<dyn HttpClient>, String> {
    if matches!(
        config.disabled_reason,
        Some(
            McpServerDisabledReason::Requirements { .. }
                | McpServerDisabledReason::ExplicitAndRequirements { .. }
        )
    ) {
        return Err("the MCP server is disabled by managed requirements".to_string());
    }
    let codex_config::McpServerTransportConfig::StreamableHttp {
        url,
        http_headers_helper: Some(helper),
        ..
    } = &config.transport
    else {
        return Ok(client);
    };
    if !config.is_local_environment() {
        return Err("HTTP headers helpers can only run in the local environment".to_string());
    }
    with_http_headers_helper(client, wire_url.unwrap_or(url), helper, local_process_cwd)
        .map_err(|error| error.to_string())
}

impl McpRuntimeContext {
    pub fn new(environment_manager: Arc<EnvironmentManager>, local_process_cwd: PathBuf) -> Self {
        let local_http_client = Arc::new(
            RouteAwareHttpClient::new(environment_manager.http_client_factory().clone())
                .with_tls_backend_fallback(),
        );
        Self {
            apps_discovery_model: None,
            connection_pool: None,
            environment_manager,
            environment_selections: Arc::default(),
            ready_environments: HashMap::new(),
            local_process_cwd,
            local_http_client,
        }
    }

    /// Uses this process's pool for compatible local stdio servers using MCP 2026-07-28.
    pub fn with_connection_pool(mut self, pool: McpConnectionPool) -> Self {
        self.connection_pool = Some(pool);
        self
    }

    /// A worker pins its retained handles even while unavailable, so lookup
    /// cannot fall back to another registration with the same ID.
    pub fn with_selected_environments(
        mut self,
        environment_selections: Arc<[TurnEnvironmentSelection]>,
        ready_environments: HashMap<String, Arc<Environment>>,
    ) -> Self {
        self.environment_selections = environment_selections;
        self.ready_environments = ready_environments;
        self
    }

    pub(crate) fn local_process_cwd(&self) -> PathBuf {
        self.local_process_cwd.clone()
    }

    pub(crate) fn http_client_factory(&self) -> codex_http_client::HttpClientFactory {
        self.environment_manager.http_client_factory().clone()
    }

    pub(crate) fn set_local_http_client(&mut self, client: Arc<dyn HttpClient>) {
        self.local_http_client = client;
    }

    pub(crate) fn local_http_client(&self) -> Arc<dyn HttpClient> {
        Arc::clone(&self.local_http_client)
    }

    #[cfg(unix)]
    pub(crate) fn desktop_http_client(
        &self,
        id: uuid::Uuid,
    ) -> std::io::Result<Arc<dyn HttpClient>> {
        let path =
            codex_uds::prepare_shared_daemon_socket_directory()?.join(format!("desktop-{id}.sock"));
        Ok(Arc::new(RouteAwareHttpClient::for_unix_socket(
            self.environment_manager.http_client_factory().clone(),
            path,
        )))
    }

    pub(crate) fn resolve_server_environment(
        &self,
        server_name: &str,
        config: &codex_config::McpServerConfig,
    ) -> Result<Option<Arc<Environment>>, String> {
        // Ambient HTTP and dynamically attached executors do not grant permission
        // to run a headers helper on the host.
        if config.is_local_environment()
            && matches!(
                config.transport,
                codex_config::McpServerTransportConfig::StreamableHttp {
                    http_headers_helper: Some(_),
                    ..
                }
            )
            && !self.environment_manager.has_local_runtime()
        {
            return Err(format!(
                "HTTP headers helper for MCP server `{server_name}` requires a local runtime"
            ));
        }

        if let Some(environment) = self
            .ready_environments
            .get(&config.environment_id)
            .cloned()
            .or_else(|| {
                self.environment_manager
                    .get_environment(&config.environment_id)
            })
        {
            return Ok(Some(environment));
        }

        // HTTP can use the ambient client without a registered local executor.
        if config.is_local_environment() {
            return match config.transport {
                codex_config::McpServerTransportConfig::Stdio { .. } => Err(format!(
                    "local stdio MCP server `{server_name}` requires a local environment"
                )),
                codex_config::McpServerTransportConfig::StreamableHttp { .. } => Ok(None),
            };
        }

        Err(format!(
            "MCP server `{server_name}` references unknown environment id `{}`",
            config.environment_id
        ))
    }

    /// Resolves local MCP's specialized HTTP capability or the selected remote capability.
    pub fn resolve_http_client(
        &self,
        server_name: &str,
        config: &codex_config::McpServerConfig,
    ) -> Result<Arc<dyn HttpClient>, String> {
        // OAuth login can name a disabled catalog entry directly. Do not let it
        // use an executor retained solely to reserve an unavailable target's ID.
        let id = &config.environment_id;
        if !config.enabled
            && self.ready_environments.contains_key(id)
            && self.environment_selections.iter().any(|selection| {
                selection.environment_id == *id
                    && matches!(
                        selection.config,
                        EnvironmentConfigState::Pending | EnvironmentConfigState::Failed(_)
                    )
            })
        {
            return Err(format!(
                "environment `{id}` is unavailable for MCP server `{server_name}`"
            ));
        }

        let environment = self.resolve_server_environment(server_name, config)?;
        self.http_client_for_server(config, environment.as_ref())
    }

    pub(crate) fn http_client_for_server(
        &self,
        config: &codex_config::McpServerConfig,
        environment: Option<&Arc<Environment>>,
    ) -> Result<Arc<dyn HttpClient>, String> {
        let client = match environment {
            Some(environment) if environment.is_remote() => environment.get_http_client(),
            Some(_) | None => self.local_http_client(),
        };
        apply_http_headers_helper(client, config, self.local_process_cwd())
    }
}

pub(crate) fn emit_duration(metric: &str, duration: Duration, tags: &[(&str, &str)]) {
    if let Some(metrics) = codex_otel::global() {
        let _ = metrics.record_duration(metric, duration, tags);
    }
}

#[cfg(test)]
mod tests {
    use codex_utils_path_uri::PathUri;
    use std::collections::HashMap;

    use codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID;
    use codex_config::McpServerConfig;
    use codex_config::McpServerTransportConfig;
    use codex_exec_server::EnvironmentManager;
    use codex_exec_server_test_support::environment_manager_without_environments;
    use codex_utils_path_uri::LegacyAppPathString;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::McpServerPermissions;

    fn stdio_server(environment_id: &str) -> McpServerConfig {
        McpServerConfig {
            auth: Default::default(),
            transport: McpServerTransportConfig::Stdio {
                command: "echo".to_string(),
                args: Vec::new(),
                env: None,
                env_vars: Vec::new(),
                cwd: None,
            },
            environment_id: environment_id.to_string(),
            enabled: true,
            required: false,
            startup_readiness: Default::default(),
            supports_parallel_tool_calls: false,
            tool_input_schema_max_bytes: None,
            omit_tools_from: None,
            disabled_reason: None,
            upstream_url: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
            default_tools_approval_mode: None,
            enabled_tools: None,
            disabled_tools: None,
            scopes: None,
            oauth: None,
            oauth_resource: None,
            tools: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn publication_gate_opens_only_for_the_winning_candidate() {
        let (publish, gate) = McpPublicationGate::pending();
        let wait = tokio::spawn(gate.wait());
        tokio::task::yield_now().await;
        assert!(!wait.is_finished());

        publish.send(true).expect("publish candidate");
        assert!(wait.await.expect("gate task"));

        let (publish, gate) = McpPublicationGate::pending();
        drop(publish);
        assert!(!gate.wait().await);
    }

    #[tokio::test]
    async fn cached_bindings_follow_the_clients_catalog_revision() -> anyhow::Result<()> {
        let codex_home = tempfile::tempdir()?;
        let cache_context = crate::connection_manager::tests::shared_apps_context(
            &ConnectorRuntimeManager::default(),
            codex_home.path().to_path_buf(),
            ConnectorRuntimeContextKey::personal(
                /*account_id*/ None, /*chatgpt_user_id*/ None,
            ),
        );
        let connections =
            crate::connection_manager::tests::create_test_manager_with_ready_apps_client(
                cache_context,
                "search",
                /*list_started*/ None,
                /*release_list*/ None,
            )
            .await?;
        // Complete the fixture's shared startup future before testing stable reuse.
        connections.list_all_tools().await;
        let mut config = crate::mcp::tests::test_mcp_config(codex_home.path().to_path_buf());
        config.server_permissions.insert(
            crate::McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
            McpServerPermissions::Thread,
        );
        let published = Arc::new(PublishedMcpRuntime {
            startup_input: None,
            connections: Arc::clone(&connections),
            config: Some(Arc::new(config)),
            auth: None,
            auth_token: None,
            auth_manager: None,
            auth_owner: None,
            auth_generation: Arc::new(()),
            plugins_available: false,
            ready_selected_capability_roots: Vec::new(),
            environment_selections: Arc::default(),
            ready_environments: HashMap::new(),
            cached_binding: Mutex::new(None),
        });
        let runtime = McpRuntime::empty(/*prefix_mcp_tool_names*/ true);
        runtime.current.store(Arc::clone(&published));
        runtime
            .latest_call_tool_without_attribution(
                CODEX_APPS_MCP_SERVER_NAME,
                /*environment_id*/ None,
                "search",
                /*arguments*/ None,
                /*meta*/ None,
            )
            .await?;
        assert!(published.cached_binding.lock().unwrap().is_none());
        let before = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("initial binding");
        let repeated = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("cached initial binding");
        assert!(Arc::ptr_eq(&before, &repeated));

        connections.refresh_codex_apps_tools_for_discovery().await?;

        let refreshed = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("refreshed binding");
        assert!(!Arc::ptr_eq(&before, &refreshed));
        let call = refreshed
            .prepare_call(
                &crate::McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
                "search",
            )
            .expect("refreshed call");
        let error = call
            .call_with_preparation(/*requested_timeout*/ None, || async {
                Err(anyhow::anyhow!("reached refreshed call preparation"))
            })
            .await
            .expect_err("stop before dispatch");
        assert!(
            error
                .to_string()
                .contains("reached refreshed call preparation")
        );
        let repeated = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("cached refreshed binding");
        assert!(Arc::ptr_eq(&refreshed, &repeated));
        let released = Arc::downgrade(&refreshed);
        let catalog = Arc::downgrade(&refreshed.catalog);
        drop(refreshed);
        drop(repeated);
        assert!(
            released.upgrade().is_none(),
            "the runtime cache must not pin an unused binding"
        );
        let rebound = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("rebound catalog");
        assert!(Arc::ptr_eq(
            &catalog.upgrade().expect("retained descriptions"),
            &rebound.catalog
        ));
        let call = rebound
            .prepare_call(
                &crate::McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
                "search",
            )
            .expect("rebound call");
        call.call(
            /*arguments*/ None, /*meta*/ None, /*timeout*/ None,
        )
        .await?;
        let templates = rebound
            .list_resource_templates(
                &crate::McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
                /*params*/ None,
            )
            .await?;
        assert_eq!(
            templates.resource_templates,
            vec![rmcp::model::ResourceTemplate::new(
                "test://{id}",
                "test-template"
            )]
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_bindings_are_scoped_to_the_published_runtime() {
        let published = Arc::new(PublishedMcpRuntime {
            startup_input: None,
            connections: Arc::new(McpConnectionSet::empty(/*prefix_mcp_tool_names*/ true)),
            config: Some(Arc::new(crate::mcp::tests::test_mcp_config(
                std::env::temp_dir(),
            ))),
            auth: None,
            auth_token: None,
            auth_manager: None,
            auth_owner: None,
            auth_generation: Arc::new(()),
            plugins_available: false,
            ready_selected_capability_roots: Vec::new(),
            environment_selections: Arc::default(),
            ready_environments: HashMap::new(),
            cached_binding: Mutex::new(None),
        });
        let first = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("first binding");
        let repeated = McpRuntime::binding_from_published_runtime(
            Arc::clone(&published),
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("repeated binding");
        assert!(Arc::ptr_eq(&first, &repeated));

        let previous = Arc::into_inner(published).expect("published runtime has no other owners");
        let republished = Arc::new(PublishedMcpRuntime {
            cached_binding: Mutex::new(None),
            ..previous
        });
        let refreshed = McpRuntime::binding_from_published_runtime(
            republished,
            /*model*/ None,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
        .expect("republished binding");
        assert!(!Arc::ptr_eq(&first, &refreshed));
    }

    fn http_server(environment_id: &str) -> McpServerConfig {
        McpServerConfig {
            auth: Default::default(),
            transport: McpServerTransportConfig::StreamableHttp {
                url: "http://127.0.0.1:1".to_string(),
                bearer_token_env_var: None,
                http_headers: None,
                env_http_headers: None,
                http_headers_helper: None,
                http_headers_helper_env_vars: None,
            },
            environment_id: environment_id.to_string(),
            ..stdio_server(environment_id)
        }
    }

    #[test]
    fn local_stdio_requires_local_stdio_availability() {
        let runtime_context = McpRuntimeContext::new(
            Arc::new(environment_manager_without_environments()),
            PathBuf::from("/tmp"),
        );

        let error = match runtime_context
            .resolve_server_environment("stdio", &stdio_server(DEFAULT_MCP_SERVER_ENVIRONMENT_ID))
        {
            Ok(_) => panic!("local stdio MCP should require a local environment"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            "local stdio MCP server `stdio` requires a local environment"
        );
    }

    #[test]
    fn local_http_does_not_require_local_stdio_availability() {
        let runtime_context = McpRuntimeContext::new(
            Arc::new(environment_manager_without_environments()),
            PathBuf::from("/tmp"),
        );

        let resolved_runtime = match runtime_context
            .resolve_server_environment("http", &http_server(DEFAULT_MCP_SERVER_ENVIRONMENT_ID))
        {
            Ok(resolved_runtime) => resolved_runtime,
            Err(error) => panic!("local HTTP MCP should resolve: {error}"),
        };
        assert!(resolved_runtime.is_none());
    }

    #[tokio::test]
    async fn http_headers_helper_requires_a_host_runtime() -> anyhow::Result<()> {
        let config: McpServerConfig = serde_json::from_value(serde_json::json!({
            "url": "http://127.0.0.1:1",
            "http_headers_helper": "echo {}",
        }))
        .expect("HTTP server with an implicit local environment");
        let remote_url = "ws://127.0.0.1:1".to_string();
        let hosted = environment_manager_without_environments();
        hosted.upsert_environment(
            "remote".to_string(),
            remote_url.clone(),
            /*connect_timeout*/ None,
        )?;
        let hosted = McpRuntimeContext::new(Arc::new(hosted), std::env::temp_dir());
        assert_eq!(
            hosted.resolve_http_client("http", &config).err().as_deref(),
            Some("HTTP headers helper for MCP server `http` requires a local runtime")
        );

        let paths = codex_exec_server::ExecServerRuntimeOptions::new(
            std::env::current_exe()?,
            /*codex_linux_sandbox_exe*/ None,
        )?;
        let remote_only = EnvironmentManager::create_for_tests(Some(remote_url), Some(paths)).await;
        assert!(remote_only.try_local_environment().is_none());
        for manager in [EnvironmentManager::default_for_tests(), remote_only] {
            let local = McpRuntimeContext::new(Arc::new(manager), std::env::temp_dir());
            let client = local
                .resolve_http_client("http", &config)
                .expect("a local runtime permits the helper");
            assert!(!Arc::ptr_eq(&client, &local.local_http_client()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn local_http_client_is_shared_across_resolution_and_context_clones() {
        for environment_manager in [
            EnvironmentManager::default_for_tests(),
            environment_manager_without_environments(),
        ] {
            let runtime_context =
                McpRuntimeContext::new(Arc::new(environment_manager), PathBuf::from("/tmp"));
            let config = http_server(DEFAULT_MCP_SERVER_ENVIRONMENT_ID);
            let first_client = runtime_context
                .resolve_http_client("http", &config)
                .expect("first local HTTP capability should resolve");
            let repeated_client = runtime_context
                .resolve_http_client("http", &config)
                .expect("repeated local HTTP capability should resolve");
            let resolved_environment = runtime_context
                .resolve_server_environment("http", &config)
                .expect("local HTTP environment should resolve");
            let startup_client = runtime_context
                .http_client_for_server(&config, resolved_environment.as_ref())
                .expect("startup local HTTP capability should resolve");
            let cloned_client = runtime_context
                .clone()
                .resolve_http_client("http", &config)
                .expect("cloned local HTTP capability should resolve");

            assert!(Arc::ptr_eq(&first_client, &repeated_client));
            assert!(Arc::ptr_eq(&first_client, &startup_client));
            assert!(Arc::ptr_eq(&first_client, &cloned_client));
        }
    }

    #[test]
    fn unknown_explicit_environment_is_rejected() {
        let runtime_context = McpRuntimeContext::new(
            Arc::new(environment_manager_without_environments()),
            PathBuf::from("/tmp"),
        );

        let error =
            match runtime_context.resolve_server_environment("stdio", &stdio_server("remote")) {
                Ok(_) => panic!("unknown MCP environment should fail"),
                Err(error) => error,
            };
        assert_eq!(
            error,
            "MCP server `stdio` references unknown environment id `remote`"
        );
    }

    #[tokio::test]
    async fn explicit_remote_stdio_and_http_accept_named_environment() {
        let runtime_context = McpRuntimeContext::new(
            Arc::new(
                EnvironmentManager::create_for_tests(
                    Some("ws://127.0.0.1:8765".to_string()),
                    /*local_runtime_paths*/ None,
                )
                .await,
            ),
            PathBuf::from("/tmp"),
        );

        let mut remote_stdio = stdio_server("remote");
        let McpServerTransportConfig::Stdio { cwd, .. } = &mut remote_stdio.transport else {
            unreachable!("stdio helper should build stdio transport");
        };
        *cwd = Some(LegacyAppPathString::from_path(&std::env::temp_dir()));
        for resolved_runtime in [
            runtime_context.resolve_server_environment("stdio", &remote_stdio),
            runtime_context.resolve_server_environment("http", &http_server("remote")),
        ] {
            let resolved_runtime = match resolved_runtime {
                Ok(resolved_runtime) => resolved_runtime,
                Err(error) => panic!("remote MCP should resolve: {error}"),
            };
            assert!(resolved_runtime.is_some());
        }

        let mut remote_http_with_helper = http_server("remote");
        let McpServerTransportConfig::StreamableHttp {
            http_headers_helper,
            ..
        } = &mut remote_http_with_helper.transport
        else {
            unreachable!("HTTP helper should build streamable HTTP transport");
        };
        *http_headers_helper = Some(codex_config::McpHttpHeadersHelper::new(
            "helper-that-must-not-run",
        ));
        let error = match runtime_context.resolve_http_client("http", &remote_http_with_helper) {
            Ok(_) => panic!("remote HTTP helper should be rejected"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            "HTTP headers helpers can only run in the local environment"
        );

        let remote_http = http_server("remote");
        let remote_environment = runtime_context
            .resolve_server_environment("http", &remote_http)
            .expect("remote HTTP MCP should resolve")
            .expect("remote HTTP MCP should have an environment");
        let remote_client = runtime_context
            .resolve_http_client("http", &remote_http)
            .expect("remote HTTP capability should resolve");
        assert!(Arc::ptr_eq(
            &remote_client,
            &remote_environment.get_http_client()
        ));
    }

    #[tokio::test]
    async fn remote_stdio_accepts_foreign_absolute_cwd() {
        let runtime_context = McpRuntimeContext::new(
            Arc::new(
                EnvironmentManager::create_for_tests(
                    Some("ws://127.0.0.1:8765".to_string()),
                    /*local_runtime_paths*/ None,
                )
                .await,
            ),
            PathBuf::from("/tmp"),
        );
        let mut remote_stdio = stdio_server("remote");
        let McpServerTransportConfig::Stdio { cwd, .. } = &mut remote_stdio.transport else {
            unreachable!("stdio helper should build stdio transport");
        };
        *cwd = Some(
            PathUri::parse("file:///C:/plugins/demo")
                .expect("foreign cwd URI")
                .into(),
        );

        let resolved_runtime =
            match runtime_context.resolve_server_environment("stdio", &remote_stdio) {
                Ok(resolved_runtime) => resolved_runtime,
                Err(error) => panic!("foreign cwd should resolve: {error}"),
            };
        assert!(resolved_runtime.is_some());
    }

    #[tokio::test]
    async fn local_stdio_accepts_local_environment_when_available() {
        let runtime_context = McpRuntimeContext::new(
            Arc::new(EnvironmentManager::default_for_tests()),
            PathBuf::from("/tmp"),
        );

        let resolved_runtime = match runtime_context
            .resolve_server_environment("stdio", &stdio_server(DEFAULT_MCP_SERVER_ENVIRONMENT_ID))
        {
            Ok(resolved_runtime) => resolved_runtime,
            Err(error) => panic!("local stdio MCP should resolve: {error}"),
        };
        assert!(resolved_runtime.is_some());
    }
}
