use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use codex_config::McpStartupReadiness;
use codex_connectors::ConnectorRuntimeContext;
use codex_connectors::ConnectorRuntimeFetchSource;
use futures::FutureExt;
use futures::future::join_all;
use tracing::Instrument;
use tracing::instrument;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;

use super::McpConnectionSet;
use super::McpServerView;
use crate::McpServerKey;
use crate::binding::McpBinding;
use crate::binding::McpBindingCatalog;
use crate::binding::McpCallSource;
use crate::binding::PreparedMcpCall;
use crate::binding::PreparedToolInfo;
use crate::binding_clients::McpBindingClients;
use crate::client_tool_catalog::ClientToolCatalogRevision;
use crate::client_tool_catalog::CodexAppsToolSnapshot;
use crate::client_tool_catalog::SearchListing;
use crate::client_tool_catalog::ToolCatalogSnapshot;
use crate::mcp::CODEX_APPS_MCP_SERVER_NAME;
use crate::rmcp_client::AsyncManagedClient;
use crate::rmcp_client::CODEX_APPS_REFRESH_DURATION_METRIC;
use crate::rmcp_client::MCP_TOOLS_LIST_DURATION_METRIC;
use crate::rmcp_client::ManagedClient;
use crate::rmcp_client::StartupOutcomeError;
use crate::rmcp_client::list_tools_for_client_uncached;
use crate::runtime::emit_duration;
use crate::tools::ToolInfo;
use crate::tools::normalize_tools_for_model_with_prefix;

// Model-switch discovery delays inference even when the turn never uses Search.
const SEARCH_MODEL_SWITCH_TIMEOUT: Duration = Duration::from_secs(2);
const MCP_UI_META_KEY: &str = "ui";
const MCP_UI_VISIBILITY_META_KEY: &str = "visibility";
const MCP_UI_MODEL_VISIBILITY: &str = "model";
/// Returns whether a tool may be included in model-facing tool declarations.
///
/// Tools without visibility metadata remain visible. Tools with visibility
/// metadata are hidden unless they explicitly include `model`.
///
/// <https://github.com/modelcontextprotocol/ext-apps/blob/main/specification/2026-01-26/apps.mdx#resource-discovery>
pub fn tool_is_model_visible(tool: &ToolInfo) -> bool {
    let Some(visibility) = tool
        .tool
        .meta
        .as_deref()
        .and_then(|meta| meta.get(MCP_UI_META_KEY))
        .and_then(serde_json::Value::as_object)
        .and_then(|ui| ui.get(MCP_UI_VISIBILITY_META_KEY))
        .and_then(serde_json::Value::as_array)
    else {
        return true;
    };
    visibility
        .iter()
        .any(|target| target.as_str() == Some(MCP_UI_MODEL_VISIBILITY))
}

/// Catalog identity within one published connection set, including cached declarations.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum BindingCatalogRevision {
    Ready(ClientToolCatalogRevision),
    Cached(u64),
}

enum PendingCallToolInfo {
    BindingCatalog(usize),
    Owned(PreparedToolInfo),
}

// Record exactly once, including when the caller drops the binding capture mid-wait.
struct StartupWaitOutcome {
    span: tracing::Span,
    value: &'static str,
}

impl Drop for StartupWaitOutcome {
    fn drop(&mut self) {
        self.span.record("outcome", self.value);
    }
}

fn is_search_tool(tool: &ToolInfo) -> bool {
    tool.connector_id.as_deref() == Some(codex_api::SEARCH_MCP_CONNECTOR_ID)
}

impl McpServerView {
    fn cached_tool_revision(&self) -> Option<u64> {
        self.connection
            .client
            .tool_catalog_cache_context
            .as_ref()?
            .current_revision_if(|tools| self.accepts_cached_tools(tools))
    }

    fn optional_startup_deadline(&self, grace: Duration) -> tokio::time::Instant {
        let deadline = if self.connection.startup_is_dormant() {
            tokio::time::Instant::now() + grace
        } else {
            *self
                .optional_startup_deadline
                .get_or_init(|| tokio::time::Instant::now() + grace)
        };
        self.connection
            .client
            .tool_catalog_cache_context
            .as_ref()
            .filter(|_| self.connection.startup_retries == 0)
            .map_or(deadline, |cache| {
                cache.optional_startup_deadline(deadline, grace)
            })
    }

    fn tracks_tool_list_changes(&self) -> bool {
        self.refresh_tool_list && !self.connection.client.is_codex_apps_mcp_server
    }

    fn has_pending_tool_list_change(&self, client: &ManagedClient) -> bool {
        self.tracks_tool_list_changes()
            && !client
                .tool_catalog
                .notifications_current(&client.client.tool_list_revision())
    }

    /// Only a step that actually advertises Search can require another listing.
    /// Never publish the switched definitions into the shared Apps inventory.
    async fn select_search_tools(&self, model: &str, tools: &mut Vec<ToolInfo>) -> Result<()> {
        let apps = &self.connection.client;
        let initial = apps
            .codex_apps_tools_cache_context
            .as_ref()
            .and_then(ConnectorRuntimeContext::discovery_model);
        if initial.is_none_or(|initial| initial == model) || !tools.iter().any(is_search_tool) {
            return Ok(());
        }
        let client = apps.ready_client().context("Apps client is not ready")?;
        let catalog = &client.tool_catalog;
        let revision = catalog.read(|s| s.revision).await;
        let listing = match catalog.search_listing.load_full() {
            Some(cached) if cached.model == model && cached.revision == revision => cached,
            _ => {
                let (listed, _) = list_tools_for_client_uncached(
                    CODEX_APPS_MCP_SERVER_NAME,
                    Some(model),
                    "model",
                    &client.client,
                    Some(self.refresh_timeout.min(SEARCH_MODEL_SWITCH_TIMEOUT)),
                    self.catalog_item_limit,
                    client.server_instructions.as_deref(),
                )
                .boxed()
                .await?;
                let listing = Arc::new(SearchListing {
                    model: model.to_owned(),
                    revision,
                    tools: listed.into_iter().filter(is_search_tool).collect(),
                });
                catalog.search_listing.store(Some(Arc::clone(&listing)));
                listing
            }
        };
        // Only replace existing routes. Keep other apps and the normal policy checks.
        tools.retain_mut(|tool| {
            if !is_search_tool(tool) {
                return true;
            }
            let Some(updated) = listing.tools.iter().find(|t| t.tool.name == tool.tool.name) else {
                return false;
            };
            tool.clone_from(updated);
            true
        });
        Ok(())
    }
}

impl McpConnectionSet {
    /// Observes opted-in servers at startup gates without waiting or cloning catalogs.
    pub(crate) fn record_startup_readiness(
        &self,
        phase: &'static str,
        required_servers: &[McpServerKey],
        required_plugins: &HashSet<String>,
    ) {
        if !tracing::enabled!(tracing::Level::INFO) {
            return;
        }
        for (server_name, view) in &self.servers {
            if view.startup_readiness != McpStartupReadiness::Catalog {
                continue;
            }
            let client = &view.connection.client;
            let startup_pending = !client.startup_complete.load(Ordering::Acquire);
            let cache_eligible = startup_pending && view.cached_tool_revision().is_some();
            let explicitly_required = required_servers.contains(server_name)
                || (self.is_selected_plugin_server(server_name)
                    && self
                        .plugin_id_for_server(server_name)
                        .is_some_and(|plugin_id| required_plugins.contains(plugin_id)));
            tracing::info!(
                event.name = "mcp.startup_readiness",
                server_name = %server_name,
                phase,
                startup_pending,
                startup_readiness = "catalog",
                cache_eligible,
                required = self.required_servers.binary_search(server_name).is_ok(),
                explicitly_required,
                "MCP startup readiness observed"
            );
        }
    }

    #[instrument(name = "mcp.binding.catalog_revision_wait", skip_all)]
    pub(crate) async fn stable_catalog_revisions(
        &self,
        required_servers: &[McpServerKey],
        required_plugins: &HashSet<String>,
    ) -> Option<HashMap<McpServerKey, BindingCatalogRevision>> {
        let mut revisions = HashMap::new();
        let mut notifications = Vec::new();
        for (server_name, view) in &self.servers {
            let startup_complete = view
                .connection
                .client
                .startup_complete
                .load(Ordering::Acquire);
            if !startup_complete
                || (view.startup_readiness == McpStartupReadiness::Catalog
                    && view.connection.client.ready_client().is_none())
            {
                // Explicit requirements still wait for a live connection during capture.
                if !view.allows_cached_startup()
                    || view.connection.client.cancel_token.is_cancelled()
                    || required_servers
                        .iter()
                        .any(|required| required == server_name)
                    || (self.is_selected_plugin_server(server_name)
                        && self
                            .plugin_id_for_server(server_name)
                            .is_some_and(|plugin_id| required_plugins.contains(plugin_id)))
                {
                    return None;
                }
                let revision = view.cached_tool_revision()?;
                revisions.insert(
                    server_name.clone(),
                    BindingCatalogRevision::Cached(revision),
                );
                continue;
            }
            let Some(client) = view.connection.client.ready_client() else {
                if !view.connection.client.is_codex_apps_mcp_server
                    && self.required_servers.binary_search(server_name).is_err()
                    && matches!(view.connection.client.client.peek(), Some(Err(_)))
                {
                    continue;
                }
                return None;
            };
            if client.client.is_closed().await {
                return None;
            }
            if view.tracks_tool_list_changes() {
                let changes = client.client.tool_list_revision();
                let epoch = changes.current();
                if !client.tool_catalog.notifications_current(&changes) {
                    return None;
                }
                notifications.push((changes, epoch));
            }
            let revision = client.tool_catalog.read(|catalog| catalog.revision).await;
            revisions.insert(
                server_name.clone(),
                BindingCatalogRevision::Ready(ClientToolCatalogRevision {
                    catalog: Arc::clone(&client.tool_catalog),
                    revision,
                }),
            );
        }
        // Earlier servers can notify while we await later reads. Check the original
        // epochs without yielding, even if another step already consumed the change.
        if notifications
            .iter()
            .any(|(changes, epoch)| changes.current() != *epoch)
        {
            return None;
        }
        Some(revisions)
    }

    /// Returns all tools with model-visible names normalized.
    pub async fn list_all_tools(&self) -> Vec<ToolInfo> {
        Box::pin(self.list_tools_with_errors(|_| true)).await.0
    }

    #[instrument(level = "trace", skip_all, fields(mcp_server_count = self.servers.len()))]
    pub(crate) async fn list_tools_with_errors(
        &self,
        include_server: impl Fn(&McpServerKey) -> bool,
    ) -> (Vec<ToolInfo>, HashMap<McpServerKey, String>) {
        let (tools, errors, _) = self.list_catalogs_with_errors(include_server).await;
        (tools, errors)
    }

    pub(crate) async fn list_catalogs_with_errors(
        &self,
        include_server: impl Fn(&McpServerKey) -> bool,
    ) -> (
        Vec<ToolInfo>,
        HashMap<McpServerKey, String>,
        HashMap<McpServerKey, Arc<serde_json::Value>>,
    ) {
        let mut metadata = HashMap::new();
        let mut tools = Vec::new();
        let mut errors = HashMap::new();
        let mut available_server_count = 0;
        let mut unavailable_server_count = 0;
        let exposure = self
            .config
            .as_ref()
            .map(|config| config.mcp_server_catalog.exposure())
            .unwrap_or_default();
        let server_results = join_all(
            self.servers
                .iter()
                .filter(|(name, _)| include_server(name))
                .map(|(server_name, view)| async move {
                    view.connection.client.reconnect_failed_startup().await;
                    let has_cached_tools = view.connection.client.has_cached_tools();
                    let startup_complete = view
                        .connection
                        .client
                        .startup_complete
                        .load(Ordering::Acquire);
                    let server_tools = view
                        .listed_catalog(server_name.name(), &self.tool_plugin_context, exposure)
                        .instrument(trace_span!(
                            "list_tools_for_server",
                            server_name = %server_name,
                            has_cached_tools,
                            startup_complete
                        ))
                        .await;
                    let result = match server_tools {
                        Ok(catalog) => Ok(catalog),
                        Err(error) => {
                            trace!(
                                server_name = %server_name,
                                has_cached_tools,
                                startup_complete,
                                "MCP server tools unavailable while building tool list"
                            );
                            Err(error)
                        }
                    };
                    (server_name.to_owned(), result)
                }),
        )
        .await;
        for (server_name, server_tools) in server_results {
            match server_tools {
                Ok((server_tools, meta)) => {
                    if let Some(meta) = meta {
                        metadata.insert(server_name.clone(), meta);
                    }
                    available_server_count += 1;
                    tools.extend(server_tools);
                }
                Err(error) => {
                    unavailable_server_count += 1;
                    errors.insert(server_name.clone(), error.to_string());
                }
            }
        }
        let tools = normalize_tools_for_model_with_prefix(
            tools,
            self.prefix_mcp_tool_names,
            &self.non_prefixed_mcp_tool_servers,
            exposure,
        );
        trace!(
            available_server_count,
            unavailable_server_count,
            tool_count = tools.len(),
            "built MCP tool list"
        );
        (tools, errors, metadata)
    }

    /// Start optional servers' grace period alongside the first Apps inventory.
    /// Return only the client so a replaced server can shut down during the wait.
    pub(crate) fn begin_apps_inventory_wait(&self) -> Option<AsyncManagedClient> {
        let (connection, _) = self.early_apps_discovery()?;
        if connection.startup_is_dormant() || connection.client.has_cached_tools() {
            return None;
        }

        // Binding normally waits for all servers concurrently.
        let grace = self.config.as_ref()?.optional_mcp_startup_grace;
        if !grace.is_zero() {
            for (name, view) in &self.servers {
                let client = &view.connection.client;
                if name.name() != CODEX_APPS_MCP_SERVER_NAME
                    && !client.startup_complete.load(Ordering::Acquire)
                    && !view.connection.startup_is_dormant()
                    && self.required_servers.binary_search(name).is_err()
                    && view.cached_tool_revision().is_none()
                {
                    view.optional_startup_deadline(grace);
                }
            }
        }
        Some(connection.client.clone())
    }

    #[instrument(
        name = "mcp.binding.server_startup_wait",
        skip_all,
        fields(mcp.server.name = server_name.name(), outcome),
    )]
    async fn wait_for_binding_startup(
        &self,
        server_name: &McpServerKey,
        view: &McpServerView,
        required_servers: &[McpServerKey],
        required_plugins: &HashSet<String>,
        optional_mcp_startup_grace: Duration,
    ) -> Option<Vec<ToolInfo>> {
        let mut outcome = StartupWaitOutcome {
            span: tracing::Span::current(),
            value: "interrupted",
        };
        if view
            .connection
            .client
            .startup_complete
            .load(Ordering::Acquire)
        {
            outcome.value = "already_complete";
            return None;
        }

        let required = self.required_servers.binary_search(server_name).is_ok();
        // Keep the catalog that lets us skip startup even if it expires during the wait.
        let cached_tools = view.cached_startup_tools(/*fallback*/ None).await;
        let has_cached_tools = cached_tools.is_some();
        let must_wait_for_startup = (required
            && (!view.allows_cached_startup() || !has_cached_tools))
            || required_servers
                .iter()
                .any(|required| required == server_name)
            || (self.is_selected_plugin_server(server_name)
                && self
                    .plugin_id_for_server(server_name)
                    .is_some_and(|plugin_id| required_plugins.contains(plugin_id)))
            || (server_name.name() == CODEX_APPS_MCP_SERVER_NAME && !has_cached_tools);
        if !must_wait_for_startup && has_cached_tools {
            trace!(server_name = %server_name, "using cached MCP catalog without waiting for startup");
            outcome.value = "cached";
            return cached_tools;
        }

        let result = if !must_wait_for_startup && !optional_mcp_startup_grace.is_zero() {
            let startup_deadline = view.optional_startup_deadline(optional_mcp_startup_grace);
            match tokio::time::timeout_at(startup_deadline, view.connection.client()).await {
                Ok(result) => result,
                Err(_) => {
                    trace!(server_name = %server_name, "omitting pending optional MCP server");
                    outcome.value = "timeout";
                    return cached_tools;
                }
            }
        } else {
            if !must_wait_for_startup {
                if let Some(cache) = view.connection.client.tool_catalog_cache_context.as_ref() {
                    cache.optional_startup_deadline(
                        tokio::time::Instant::now(),
                        optional_mcp_startup_grace,
                    );
                }
                let _ = view.connection.client().await;
            }
            view.connection.client().await
        };
        outcome.value = match result {
            Ok(_) => "ready",
            Err(StartupOutcomeError::Failed { .. }) => "error",
            Err(StartupOutcomeError::Cancelled) => "cancelled",
        };
        cached_tools
    }

    #[instrument(name = "capture_binding_with_metadata", level = "trace", skip_all)]
    pub(crate) async fn capture_binding_for_model(
        self: &Arc<Self>,
        model: Option<&str>,
        config: Arc<crate::McpConfig>,
        plugins_available: bool,
        required_servers: &[McpServerKey],
        required_plugins: &HashSet<String>,
    ) -> (McpBinding, bool) {
        let mut listed_tools = Vec::new();
        let mut clients = HashMap::new();
        let catalog_log_enabled = tracing::enabled!(
            target: "codex_otel.trace_safe",
            tracing::Level::INFO
        );
        let product_sku = codex_otel::bounded_product_sku(Some(
            config
                .apps_mcp_product_sku
                .as_deref()
                .unwrap_or(crate::mcp::DEFAULT_CODEX_APPS_MCP_PRODUCT_SKU),
        ))
        .unwrap_or("unknown");
        let optional_mcp_startup_grace = config.optional_mcp_startup_grace;
        let server_snapshots =
            join_all(self.servers.iter().map(|(server_name, view)| async move {
                let cached_tools = self
                    .wait_for_binding_startup(
                        server_name,
                        view,
                        required_servers,
                        required_plugins,
                        optional_mcp_startup_grace,
                    )
                    .await;
                (server_name, view, cached_tools)
            }))
            .instrument(tracing::info_span!("mcp.binding.startup_wait"))
            .await;
        let catalog = &config.mcp_server_catalog;
        let server_results = join_all(server_snapshots.into_iter().map(|(server_name, view, cached_tools)| async move {
            let startup_pending = !view
                .connection
                .client
                .startup_complete
                .load(Ordering::Acquire);
            // A transient Apps startup failure must not remove functions already discovered
            // by the model. Keep retrying even when the cached catalog supplies this step.
            view.connection.client.reconnect_failed_startup().await;
            let accepts_cached_catalog = view.startup_readiness == McpStartupReadiness::Catalog
                || (view.connection.client.is_codex_apps_mcp_server
                    && !view.connection.client.cancel_token.is_cancelled());
            let cached_tools = if startup_pending
                || (accepts_cached_catalog && view.connection.client.ready_client().is_none())
            {
                view.cached_startup_tools(cached_tools).await
            } else {
                None
            };
            let (client, mut server_tools, catalog_source) = if let Some(cached_tools) = cached_tools {
                (None, cached_tools, "cached")
            } else {
                // A server may opt out of caching after the first pass. Required catalog
                // readiness must then wait for discovery rather than silently omit its tools.
                // Apps always needs a catalog, including when its snapshot became stale between passes.
                if startup_pending
                    && server_name.name() != CODEX_APPS_MCP_SERVER_NAME
                    && !(accepts_cached_catalog
                        && self.required_servers.binary_search(server_name).is_ok())
                {
                    if let Some(warning_emitted) = &view.connection.client.startup_warning_emitted
                        && !warning_emitted.swap(true, Ordering::Relaxed)
                    {
                        warn!(target: "codex_mcp_startup", server_name = ?server_name.name(), reason = "startup still pending; omitted from this turn", "MCP server unavailable");
                    }
                    return None;
                }
                let Ok(mut client) = view.connection.client().await else {
                    trace!(server_name = %server_name, "omitting MCP server without an exact ready client");
                    return None;
                };
                let raw_name = catalog.server(server_name)
                    .map_or(server_name.name(), |server| server.name());
                view.refresh_notified_catalog(raw_name, &client).await;
                client.tool_timeout = view.tool_timeout;
                let snapshot = client.tool_catalog.read(Arc::new).await;
                let server_tools = snapshot.tools.to_vec();
                (
                    Some((Arc::new(client), snapshot)),
                    server_tools,
                    "live",
                )
            };
            // Keep the original definition and its invocation settings on a transient
            // failure. Don't memoize that fallback as a successful model switch.
            let mut cacheable = true;
            if let Some(model) = model
                && server_name.name() == CODEX_APPS_MCP_SERVER_NAME
                && let Err(error) = view.select_search_tools(model, &mut server_tools).await
            {
                warn!("keeping current Search tools after discovery failure: {error:#}");
                cacheable = false;
            }
            if client.is_none() {
                for tool in &mut server_tools {
                    if let Some(annotations) = tool.tool.annotations.as_mut() {
                        annotations.read_only_hint = None;
                    }
                }
            }
            if catalog_log_enabled {
                let plugin_id = self.plugin_id_for_server(server_name);
                let server_kind = if server_name.name() == CODEX_APPS_MCP_SERVER_NAME {
                    "codex_apps"
                } else if plugin_id.is_some() {
                    "plugin"
                } else {
                    "configured"
                };
                tracing::event!(
                    target: "codex_otel.trace_safe",
                    tracing::Level::INFO,
                    event.name = "mcp.binding_catalog",
                    product_sku,
                    server_kind,
                    plugin_id = plugin_id.unwrap_or(""),
                    catalog_source,
                    tool_count = server_tools.len(),
                    "MCP binding catalog materialized"
                );
            }
            let server_tools = view.prepare_tools_for_model(server_tools, &self.tool_plugin_context, catalog.exposure());
            Some((server_name.clone(), client, server_tools, cacheable))
        }))
        .instrument(tracing::info_span!("mcp.binding.catalog_capture"))
        .await;
        let mut cacheable = true;
        for (server_name, client, server_tools, server_cacheable) in
            server_results.into_iter().flatten()
        {
            cacheable &= server_cacheable;
            if let Some((client, snapshot)) = client {
                clients.insert(server_name, (client, snapshot));
            }
            listed_tools.extend(server_tools);
        }
        let listed_tools = normalize_tools_for_model_with_prefix(
            listed_tools,
            self.prefix_mcp_tool_names,
            &self.non_prefixed_mcp_tool_servers,
            catalog.exposure(),
        );
        let mut tools = Vec::with_capacity(listed_tools.len());
        let mut pending_calls = Vec::with_capacity(listed_tools.len());
        for tool_info in listed_tools {
            let model_visible = crate::tool_is_model_visible(&tool_info);
            if !clients.contains_key(tool_info.server_key()) {
                if model_visible {
                    tools.push(tool_info);
                }
                continue;
            }
            if config
                .permission_profile_for_server(tool_info.server_key())
                .is_none()
            {
                trace!(
                    server_name = %tool_info.server_name(),
                    tool_name = %tool_info.tool.name,
                    "omitting MCP tool without an exact ready client"
                );
                continue;
            }
            let pending_tool_info = if model_visible {
                let tool_index = tools.len();
                tools.push(tool_info);
                PendingCallToolInfo::BindingCatalog(tool_index)
            } else {
                PendingCallToolInfo::Owned(tool_info.into())
            };
            pending_calls.push(pending_tool_info);
        }
        let tools: Arc<[ToolInfo]> = tools.into();
        let mut calls = HashMap::<_, HashMap<_, _>>::with_capacity(clients.len());
        for pending_tool_info in pending_calls {
            let tool_info = match pending_tool_info {
                PendingCallToolInfo::BindingCatalog(tool_index) => {
                    PreparedToolInfo::from_binding_catalog(Arc::clone(&tools), tool_index)
                }
                PendingCallToolInfo::Owned(tool_info) => tool_info,
            };
            let key = tool_info.get().server_key();
            if config.permission_source_for_server(key).is_some() {
                calls
                    .entry(key.clone())
                    .or_default()
                    .insert(tool_info.get().tool.name.to_string(), tool_info);
            }
        }
        let catalog = Arc::new(McpBindingCatalog { tools, calls });
        (
            self.bind_catalog(catalog, clients, config, plugins_available),
            cacheable,
        )
    }

    fn bind_catalog(
        self: &Arc<Self>,
        catalog: Arc<McpBindingCatalog>,
        clients: HashMap<McpServerKey, (Arc<ManagedClient>, Arc<ToolCatalogSnapshot>)>,
        config: Arc<crate::McpConfig>,
        plugins_available: bool,
    ) -> McpBinding {
        let mut sources = HashMap::with_capacity(catalog.calls.len());
        let mut ready_clients = HashMap::with_capacity(clients.len());
        for (key, (client, snapshot)) in clients {
            if catalog.calls.contains_key(&key)
                && let Some(source) = self.call_source(&key, snapshot)
            {
                sources.insert(key.clone(), source);
            }
            ready_clients.insert(key, client);
        }
        McpBinding::new(
            Arc::clone(self),
            Arc::new(McpBindingClients::new(
                ready_clients,
                self.deferred_servers(),
            )),
            config,
            plugins_available,
            catalog,
            sources,
        )
    }

    /// Reacquire raw snapshots for this step. Idle sessions retain only the
    /// normalized tool definitions, even if a server replaces its inventory.
    pub(crate) async fn rebind_catalog(
        self: &Arc<Self>,
        catalog: Arc<McpBindingCatalog>,
        revisions: &HashMap<McpServerKey, BindingCatalogRevision>,
        config: &Arc<crate::McpConfig>,
        plugins_available: bool,
        required_servers: &[McpServerKey],
        required_plugins: &HashSet<String>,
    ) -> Option<McpBinding> {
        let mut clients = HashMap::with_capacity(revisions.len());
        for (key, revision) in revisions {
            let BindingCatalogRevision::Ready(revision) = revision else {
                continue;
            };
            let view = self.servers.get(key)?;
            let mut client = view.connection.client.ready_client()?;
            if !Arc::ptr_eq(&client.tool_catalog, &revision.catalog) {
                return None;
            }
            let snapshot = client.tool_catalog.read(Arc::new).await;
            // A notification invalidates the listing before a refresh advances its revision.
            if snapshot.revision != revision.revision || view.has_pending_tool_list_change(&client)
            {
                return None;
            }
            client.tool_timeout = view.tool_timeout;
            clients.insert(key.clone(), (Arc::new(client), snapshot));
        }
        if catalog.calls.keys().any(|key| {
            !clients.contains_key(key) || config.permission_source_for_server(key).is_none()
        }) {
            return None;
        }
        let binding = self.bind_catalog(catalog, clients, Arc::clone(config), plugins_available);
        // A pending list change leaves the raw revision untouched until discovery.
        // Also recheck servers that only had cached declarations during lookup.
        let current = self
            .stable_catalog_revisions(required_servers, required_plugins)
            .await?;
        (current == *revisions).then_some(binding)
    }

    fn deferred_servers(&self) -> Vec<McpServerKey> {
        self.servers
            .iter()
            .filter(|(_, view)| {
                view.connection.startup_is_dormant()
                    && !view.connection.client.cancel_token.is_cancelled()
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    #[instrument(level = "trace", skip_all)]
    pub(crate) async fn prepare_call_for_tool(
        self: &Arc<Self>,
        config: Arc<crate::McpConfig>,
        advertised_tool: &ToolInfo,
    ) -> Result<PreparedMcpCall> {
        let server_name = advertised_tool.server_name();
        let unavailable = || advertised_tool.unavailable_to_model_error();
        let view = self
            .servers
            .get(advertised_tool.server_key())
            .ok_or_else(unavailable)?;
        if !view.tool_filter.allows(&advertised_tool.tool.name) {
            return Err(unavailable());
        }
        // Recovery belongs to readiness, before the caller acquires the tool execution lock.
        let mut client = view
            .connection
            .client()
            .await
            .inspect_err(
                |_| tracing::error!(server = ?server_name, "MCP tool call failed during startup"),
            )
            .with_context(|| format!("Could not start MCP server `{server_name}`"))?;
        client.tool_timeout = view.tool_timeout;
        let snapshot = client.tool_catalog.read(Arc::new).await;
        let current_tool = snapshot
            .tools
            .iter()
            .find(|tool| {
                tool.server_name() == server_name
                    && tool.tool.name == advertised_tool.tool.name
                    && tool.connector_id == advertised_tool.connector_id
            })
            .ok_or_else(unavailable)?;
        let mut tool_info = view
            .prepare_tools_for_model(
                vec![current_tool.clone()],
                &self.tool_plugin_context,
                config.mcp_server_catalog.exposure(),
            )
            .pop()
            .filter(tool_is_model_visible)
            .ok_or_else(unavailable)?;
        // Preserve the globally normalized identity advertised to the model, while
        // taking schema, annotations, and approval metadata from the current catalog.
        tool_info
            .callable_namespace
            .clone_from(&advertised_tool.callable_namespace);
        tool_info
            .callable_name
            .clone_from(&advertised_tool.callable_name);
        self.prepare_call(tool_info, Arc::new(client), config, snapshot)
            .ok_or_else(unavailable)
    }

    #[instrument(level = "trace", skip_all)]
    pub(crate) async fn prepare_app_hook_call(
        self: &Arc<Self>,
        config: Arc<crate::McpConfig>,
        tool: &str,
    ) -> Result<PreparedMcpCall> {
        let server = McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME);
        self.validate_tool_call(&server, tool)?;
        let view = self
            .servers
            .get(&server)
            .context("Apps runtime is unavailable")?;
        let mut client = view
            .connection
            .client()
            .await
            .context("Could not start Apps server")?;
        view.refresh_notified_catalog(CODEX_APPS_MCP_SERVER_NAME, &client)
            .await;
        client.tool_timeout = view.tool_timeout;
        let snapshot = client.tool_catalog.read(Arc::new).await;
        let mut matches = snapshot.tools.iter().filter(|info| info.tool.name == tool);
        let info = matches.next().context("App hook tool is unavailable")?;
        anyhow::ensure!(matches.next().is_none(), "App hook tool name is ambiguous");
        let exposure = config.mcp_server_catalog.exposure();
        let tools =
            view.prepare_tools_for_model(vec![info.clone()], &self.tool_plugin_context, exposure);
        let info = normalize_tools_for_model_with_prefix(
            tools,
            self.prefix_mcp_tool_names,
            &self.non_prefixed_mcp_tool_servers,
            exposure,
        )
        .pop()
        .context("App hook tool is unavailable")?;
        self.prepare_call(info, Arc::new(client), config, snapshot)
            .context("App hook tool is unavailable")
    }

    fn call_source(
        &self,
        server: &McpServerKey,
        snapshot: Arc<ToolCatalogSnapshot>,
    ) -> Option<McpCallSource> {
        Some(McpCallSource {
            snapshot,
            metadata: self.servers.get(server)?.metadata.clone(),
            plugin_id: self.plugin_id_for_server(server).map(str::to_owned),
            selected_plugin_server: self.is_selected_plugin_server(server),
        })
    }

    fn prepare_call(
        self: &Arc<Self>,
        tool_info: impl Into<PreparedToolInfo>,
        client: Arc<ManagedClient>,
        config: Arc<crate::McpConfig>,
        tool_catalog_snapshot: Arc<ToolCatalogSnapshot>,
    ) -> Option<PreparedMcpCall> {
        let tool_info = tool_info.into();
        let source = self.call_source(tool_info.get().server_key(), tool_catalog_snapshot)?;
        PreparedMcpCall::new(
            Arc::clone(self),
            client,
            config,
            source.snapshot,
            tool_info,
            source.metadata,
            source.plugin_id,
            source.selected_plugin_server,
        )
    }

    /// Refreshes one exact Apps catalog, preserving the raw inventory for app policy.
    pub(crate) async fn refresh_codex_apps_client_catalog<G>(
        &self,
        config: &crate::McpConfig,
        validate: impl FnOnce() -> Option<G>,
    ) -> Result<Option<CodexAppsToolSnapshot>> {
        let refresh_start = Instant::now();
        let view = self
            .servers
            .get(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
            .ok_or_else(|| anyhow!("unknown MCP server '{CODEX_APPS_MCP_SERVER_NAME}'"))?;
        let Some((tools, _)) = self.refresh_codex_apps_tool_catalog(validate).await? else {
            return Ok(None);
        };
        let server_has_permission = config
            .permission_profile_for_server(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
            .is_some();
        let model_visible_tool_names = tools
            .iter()
            .filter(|tool| {
                server_has_permission
                    && view.tool_filter.allows(&tool.tool.name)
                    && self
                        .tool_plugin_context
                        .allows_connector_id(tool.connector_id.as_deref())
                    && tool_is_model_visible(tool)
            })
            .map(|tool| tool.tool.name.to_string())
            .collect();
        emit_duration(
            CODEX_APPS_REFRESH_DURATION_METRIC,
            refresh_start.elapsed(),
            &[("path", "legacy"), ("trigger", "explicit")],
        );
        Ok(Some(CodexAppsToolSnapshot {
            tools,
            model_visible_tool_names,
        }))
    }

    /// Refreshes Apps tools and returns the prepared shared-cache winner for discovery.
    pub async fn refresh_codex_apps_tools_for_discovery(&self) -> Result<Vec<ToolInfo>> {
        let refresh_start = Instant::now();
        let view = self
            .servers
            .get(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
            .ok_or_else(|| anyhow!("unknown MCP server '{CODEX_APPS_MCP_SERVER_NAME}'"))?;
        let (_, tools) = self
            .refresh_codex_apps_tool_catalog(|| Some(()))
            .await?
            .context("Apps discovery refresh skipped publication")?;
        let exposure = self
            .config
            .as_ref()
            .map(|config| config.mcp_server_catalog.exposure())
            .unwrap_or_default();
        let tools = view.prepare_tools_for_model(tools, &self.tool_plugin_context, exposure);
        let tools = normalize_tools_for_model_with_prefix(
            tools,
            self.prefix_mcp_tool_names,
            &self.non_prefixed_mcp_tool_servers,
            exposure,
        );
        emit_duration(
            CODEX_APPS_REFRESH_DURATION_METRIC,
            refresh_start.elapsed(),
            &[("path", "legacy"), ("trigger", "explicit")],
        );
        Ok(tools)
    }

    pub(crate) async fn apps_tools_from_mcp_client(&self) -> Vec<ToolInfo> {
        let Some(client) = self
            .servers
            .get(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
            .filter(|view| {
                view.connection
                    .client
                    .codex_apps_tools_cache_context
                    .as_ref()
                    .is_none_or(|context| !context.shares_account_snapshot())
            })
            .and_then(|view| view.connection.client.ready_client())
        else {
            return Vec::new();
        };
        client
            .tool_catalog
            .read(|catalog| catalog.tools.to_vec())
            .await
    }

    /// Publishes the exact client catalog and returns both raw inventories.
    async fn refresh_codex_apps_tool_catalog<G>(
        &self,
        validate: impl FnOnce() -> Option<G>,
    ) -> Result<Option<(Vec<ToolInfo>, Vec<ToolInfo>)>> {
        let view = self
            .servers
            .get(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
            .ok_or_else(|| anyhow!("unknown MCP server '{CODEX_APPS_MCP_SERVER_NAME}'"))?;
        let managed_client = view
            .connection
            .client()
            .instrument(tracing::info_span!("mcp.apps.client_ready_wait"))
            .await
            .context("failed to get client")?;
        let Some((tools, list_start)) = managed_client
            .tool_catalog
            .refresh(
                || async {
                    let list_start = Instant::now();
                    let fetch_ticket = managed_client.codex_apps_tools_cache_context.as_ref().map(
                        |cache_context| {
                            cache_context.begin_fetch(ConnectorRuntimeFetchSource::HardRefresh)
                        },
                    );
                    let (client_tools, meta) = list_tools_for_client_uncached(
                        CODEX_APPS_MCP_SERVER_NAME,
                        managed_client
                            .codex_apps_tools_cache_context
                            .as_ref()
                            .and_then(ConnectorRuntimeContext::discovery_model),
                        /*codex_apps_refresh_trigger*/ "explicit",
                        &managed_client.client,
                        view.tool_timeout,
                        view.catalog_item_limit,
                        managed_client.server_instructions.as_deref(),
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "failed to refresh tools for MCP server '{CODEX_APPS_MCP_SERVER_NAME}'"
                        )
                    })?;
                    Ok((client_tools, meta, (fetch_ticket, list_start)))
                },
                validate,
                |client_tools, meta, (fetch_ticket, list_start)| {
                    // Discovery can accept another scope's winner; executable catalogs
                    // receive only the latest successful fetch from their own scope.
                    let tools = match (
                        managed_client.codex_apps_tools_cache_context.as_ref(),
                        fetch_ticket,
                    ) {
                        (Some(cache_context), Some(fetch_ticket)) => cache_context
                            .publish_runtime_if_newest_accepted(
                                fetch_ticket,
                                &managed_client.server_info,
                                client_tools.to_vec(),
                                meta,
                            )
                            .tools()
                            .to_vec(),
                        (None, None) => client_tools.to_vec(),
                        _ => unreachable!("Codex Apps fetch ticket requires cache context"),
                    };
                    (tools, list_start)
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let client_tools = managed_client
            .tool_catalog
            .read(|catalog| catalog.tools.to_vec())
            .await;
        emit_duration(
            MCP_TOOLS_LIST_DURATION_METRIC,
            list_start.elapsed(),
            &[("cache", "miss")],
        );
        Ok(Some((client_tools, tools)))
    }
}
