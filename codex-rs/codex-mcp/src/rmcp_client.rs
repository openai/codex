//! RMCP client lifecycle for MCP server connections.
//!
//! This module owns startup of individual RMCP clients: building the transport,
//! initializing the server, listing raw tools, applying per-server tool filters,
//! and exposing cached Codex Apps tools while a client is still connecting.
//! Initialization capabilities survive tool-discovery failures and reset on a new attempt.
//! Apps discovery stays nonblocking; invocations can join the shared startup retry.
//! Executor-discovered environment credentials remain executor-bound across those attempts.
//! Higher-level aggregation and resource/tool APIs live in
//! [`crate::connection_manager`].

#[path = "rmcp_client/managed_client.rs"]
mod managed_client;
#[path = "rmcp_client/status.rs"]
mod status;

#[cfg(test)]
#[path = "rmcp_client/apps_startup_tests.rs"]
mod apps_startup_tests;
#[cfg(test)]
#[path = "rmcp_client/provenance_tests.rs"]
mod provenance_tests;

pub(crate) use managed_client::ManagedClient;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::McpServerKey;
use crate::auth::McpAuthProvider;
use crate::client_tool_catalog::ClientToolCatalog;
use crate::codex_apps::normalize_codex_apps_callable_name;
use crate::codex_apps::normalize_codex_apps_callable_namespace;
use crate::codex_apps::normalize_codex_apps_tool_title;
use crate::codex_apps::prepare_openai_file_params_for_model;
use crate::connection_pool::ConnectionKey;
use crate::connection_pool::ConnectionSharing;
use crate::connection_pool::ConnectionSlot;
use crate::connection_pool::LEASE_CAPABILITY;
use crate::connection_pool::SharingNegotiation;
use crate::elicitation::ElicitationRequestManager;
use crate::executor_environment_http_client::ExecutorEnvironmentHttpClient;
use crate::mcp::CODEX_APPS_MCP_SERVER_NAME;
use crate::mcp::ToolPluginContext;
use crate::openai_docs_source_attribution::maybe_with_openai_docs_source_attribution;
use crate::pagination::collect_paginated_with_limit;
use crate::runtime::McpRuntimeContext;
use crate::runtime::emit_duration;
use crate::server::EffectiveMcpServer;
use crate::server::McpCredentialPolicy;
use crate::server::has_explicit_http_authorization;
use crate::tool_catalog_cache::McpToolCatalogCacheContext;
use crate::tool_catalog_cache::McpToolCatalogFetchTicket;
use crate::tools::ToolInfo;
use anyhow::Result;
use anyhow::anyhow;
use async_channel::Sender;
use codex_async_utils::CancelErr;
use codex_async_utils::OrCancelExt;
use codex_config::McpServerAuth;
use codex_config::McpServerConfig;
use codex_config::McpServerTransportConfig;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_connectors::ConnectorRuntimeContext;
use codex_connectors::ConnectorRuntimeSnapshot;
use codex_exec_server::Environment;
use codex_login::AuthChangeState;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpStartupStatus;
use codex_protocol::protocol::McpStartupUpdateEvent;
use codex_rmcp_client::EmaAuthFailure;
use codex_rmcp_client::EmaTokenSourceError;
use codex_rmcp_client::ExecutorStdioServerLauncher;
use codex_rmcp_client::LocalStdioServerLauncher;
use codex_rmcp_client::McpOAuthRefreshMode;
use codex_rmcp_client::McpProtocolMode;
use codex_rmcp_client::RmcpClient;
use codex_rmcp_client::StdioServerLauncher;
use codex_rmcp_client::StreamableHttpBearerToken;
use codex_rmcp_client::StreamableHttpRedirectMode;
use codex_rmcp_client::ToolWithConnectorId;
use codex_rmcp_client::is_authentication_required_error;
use codex_rmcp_client::startup_http_status;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use rmcp::model::ClientCapabilities;
use rmcp::model::ElicitationCapability;
use rmcp::model::Implementation;
use rmcp::model::InitializeRequestParams;
use rmcp::model::ProtocolVersion;
use rmcp::model::ServerPeerInfo;
use rmcp::model::Tool as RmcpTool;
use tokio::sync::watch;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tracing::instrument;
use tracing::warn;

/// Experimental client/server capability for call-scoped network policy metadata.
pub const MCP_NETWORK_POLICY_META_CAPABILITY: &str = "codex/network-policy-meta";
/// Experimental MCP server capability for development and testing only; production servers should
/// not use it. Its `cacheable: false` property disables sharing tool definitions across connections.
const MCP_TOOL_CATALOG_CACHE_CAPABILITY: &str = "codex/tool-catalog-cache";
const MCP_TOOL_CATALOG_CACHEABLE_PROPERTY: &str = "cacheable";
// Bound only the model-visible attribution note, not plugin membership or tool availability.
const MAX_PLUGIN_PROVENANCE_BYTES: usize = 1_024;
pub(crate) const MCP_TOOLS_LIST_DURATION_METRIC: &str = "codex.mcp.tools.list.duration_ms";
pub(crate) const MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.duration_ms";
pub(crate) const CODEX_APPS_REFRESH_DURATION_METRIC: &str = "codex.apps.refresh.duration_ms";
pub(crate) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) const CODEX_APPS_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const CODEX_APPS_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);

const UNTRUSTED_CONNECTOR_META_KEYS: &[&str] = &[
    "connector_id",
    "connector_name",
    "connector_display_name",
    "connector_description",
    "connectorDescription",
];

pub(crate) type ManagedClientFuture =
    Shared<BoxFuture<'static, Result<ManagedClient, StartupOutcomeError>>>;
type StartupShutdown = Shared<BoxFuture<'static, Result<(), String>>>;

#[derive(Default)]
struct CodexAppsStartupReconnectState {
    current_client: Option<ManagedClient>,
    last_error: Option<StartupOutcomeError>,
    reconnect_in_flight: Option<ManagedClientFuture>,
    consecutive_failures: u32,
    retry_not_before: Option<TokioInstant>,
}

#[derive(Clone)]
struct CodexAppsStartupStatusContext {
    submit_id: String,
    server_key: McpServerKey,
    tx_event: Sender<Event>,
}

pub(crate) struct CodexAppsStartupReconnect {
    factory: Arc<dyn Fn() -> ManagedClientFuture + Send + Sync>,
    state: StdMutex<CodexAppsStartupReconnectState>,
    startup_status_context: Option<CodexAppsStartupStatusContext>,
}

impl CodexAppsStartupReconnect {
    pub(crate) fn new(factory: Arc<dyn Fn() -> ManagedClientFuture + Send + Sync>) -> Self {
        Self {
            factory,
            state: StdMutex::new(CodexAppsStartupReconnectState::default()),
            startup_status_context: None,
        }
    }

    fn with_startup_status_context(
        mut self,
        submit_id: String,
        server_key: McpServerKey,
        tx_event: Option<Sender<Event>>,
    ) -> Self {
        self.startup_status_context = tx_event.map(|tx_event| CodexAppsStartupStatusContext {
            submit_id,
            server_key,
            tx_event,
        });
        self
    }

    fn current_client(&self) -> Option<ManagedClient> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_client
            .clone()
    }

    pub(crate) fn reconnect_in_background(self: &Arc<Self>) -> Option<ManagedClientFuture> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(attempt) = &state.reconnect_in_flight {
            return Some(attempt.clone());
        }
        if state.current_client.is_some()
            || state
                .retry_not_before
                .is_some_and(|retry_not_before| TokioInstant::now() < retry_not_before)
        {
            return None;
        }

        let reconnect = Arc::clone(self);
        let attempt = async move {
            let started_at = Instant::now();
            let result = (reconnect.factory)().await;
            let duration_ms = elapsed_ms(started_at);
            let startup_status_context = reconnect.startup_status_context.clone();
            let recovered = {
                let mut state = reconnect
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.reconnect_in_flight = None;
                match &result {
                    Ok(client) => {
                        state.current_client = Some(client.clone());
                        state.last_error = None;
                        state.consecutive_failures = 0;
                        state.retry_not_before = None;
                        true
                    }
                    Err(error) => {
                        state.last_error = Some(error.clone());
                        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                        let retry_after = reconnect_backoff(state.consecutive_failures);
                        state.retry_not_before = Some(TokioInstant::now() + retry_after);
                        warn!(
                            error = %error,
                            retry_after_ms = retry_after.as_millis(),
                            "Apps MCP startup reconnect failed; continuing with cached tools"
                        );
                        false
                    }
                }
            };

            if recovered && let Some(context) = startup_status_context {
                let _ = context
                    .tx_event
                    .send(Event {
                        id: context.submit_id,
                        msg: EventMsg::McpStartupUpdate(McpStartupUpdateEvent {
                            server: context.server_key.name().to_owned(),
                            environment_id: context
                                .server_key
                                .scoped_environment_id()
                                .map(str::to_owned),
                            status: McpStartupStatus::Ready,
                            duration_ms: Some(duration_ms),
                        }),
                    })
                    .await;
            }
            result
        }
        .boxed()
        .shared();
        state.reconnect_in_flight = Some(attempt.clone());
        drop(state);
        // Keep recovery running if the invocation waiting for it is cancelled.
        tokio::spawn(attempt.clone());
        Some(attempt)
    }
}

fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) struct StartupMeasurement {
    duration_ms: u64,
    succeeded: bool,
}

impl StartupMeasurement {
    pub(crate) fn new(
        started_at: Instant,
        outcome: &Result<ManagedClient, StartupOutcomeError>,
    ) -> Self {
        Self {
            duration_ms: elapsed_ms(started_at),
            succeeded: outcome.is_ok(),
        }
    }

    pub(crate) fn duration_ms_for(&self, status: &McpStartupStatus) -> Option<u64> {
        // Apps recovery or a legacy fallback may have supplied a working client
        // after the attempt we timed failed.
        match status {
            McpStartupStatus::Ready => self.succeeded.then_some(self.duration_ms),
            McpStartupStatus::Failed { .. } => (!self.succeeded).then_some(self.duration_ms),
            McpStartupStatus::Starting | McpStartupStatus::Cancelled => None,
        }
    }
}

pub(crate) fn reconnect_backoff(consecutive_failures: u32) -> Duration {
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    CODEX_APPS_RECONNECT_INITIAL_BACKOFF
        .saturating_mul(1 << exponent)
        .min(CODEX_APPS_RECONNECT_MAX_BACKOFF)
}

#[derive(Clone)]
struct ManagedClientStartup {
    ema_auth: Option<Result<crate::ema_auth::EmaConnectionAuth, StartupOutcomeError>>,
    originator: AuthStorageOriginator,
    server_key: McpServerKey,
    server: EffectiveMcpServer,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    oauth_refresh_mode: McpOAuthRefreshMode,
    tx_event: Option<Sender<Event>>,
    elicitation_requests: ElicitationRequestManager,
    codex_apps_tools_cache_context: Option<ConnectorRuntimeContext<ToolInfo>>,
    tool_catalog_cache_context: Option<McpToolCatalogCacheContext>,
    runtime_context: McpRuntimeContext,
    resolved_environment: std::result::Result<Option<Arc<Environment>>, String>,
    runtime_auth_provider: Option<McpAuthProvider>,
    client_elicitation_capability: ElicitationCapability,
    client_mcp_extensions: ClientMcpExtensions,
    auth_changes: Option<watch::Receiver<AuthChangeState>>,
    protocol_mode: McpProtocolMode,
    session_tags: DiscoveryTags,
    catalog_item_limit: usize,
    cancel_token: CancellationToken,
    startup_complete: Arc<AtomicBool>,
    startup_warning_emitted: Option<Arc<AtomicBool>>,
    server_capabilities: Arc<StdMutex<Option<serde_json::Value>>>,
}

impl ManagedClientStartup {
    fn start(
        &self,
        sharing_declined: Option<CancellationToken>,
        publish_apps: Option<watch::Sender<Option<std::sync::Weak<RmcpClient>>>>,
    ) -> impl Future<Output = Result<ManagedClient, StartupOutcomeError>> + Send + use<> {
        // A new attempt must not expose capabilities from an earlier connection.
        *self
            .server_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let Self {
            ema_auth,
            originator,
            server_key,
            server,
            store_mode,
            keyring_backend_kind,
            oauth_refresh_mode,
            tx_event,
            elicitation_requests,
            codex_apps_tools_cache_context,
            tool_catalog_cache_context,
            runtime_context,
            resolved_environment,
            runtime_auth_provider,
            client_elicitation_capability,
            client_mcp_extensions,
            auth_changes,
            protocol_mode,
            session_tags,
            catalog_item_limit,
            cancel_token,
            startup_complete,
            startup_warning_emitted,
            server_capabilities,
        } = self.clone();
        let server_name = server_key.name().to_owned();
        let is_codex_apps_mcp_server = server_name == CODEX_APPS_MCP_SERVER_NAME;
        let startup_timeout = server
            .config()
            .startup_timeout_sec
            .unwrap_or(DEFAULT_STARTUP_TIMEOUT);
        let cancel_token_for_fut = cancel_token;
        let startup = async move {
            let tool_catalog_fetch_ticket = tool_catalog_cache_context
                .as_ref()
                .map(McpToolCatalogCacheContext::begin_fetch);
            let refresh_start = is_codex_apps_mcp_server.then(Instant::now);
            let mut stdio_client = None;
            let outcome = match async {
                if let Err(error) = validate_mcp_server_name(&server_name) {
                    return Err(error.into());
                }

                let mut client = match tokio::time::timeout(
                    startup_timeout,
                    make_rmcp_client(
                        ema_auth,
                        &server_key,
                        server.clone(),
                        store_mode,
                        keyring_backend_kind,
                        oauth_refresh_mode,
                        runtime_context,
                        resolved_environment,
                        runtime_auth_provider,
                        protocol_mode,
                    ),
                )
                .await
                {
                    Ok(result) => {
                        result?.with_read_only_tools(server.requires_read_only_mcp_tools())
                    }
                    Err(_) => {
                        return Err(StartupOutcomeError::from(anyhow!(
                            "MCP client startup timed out after {startup_timeout:?}"
                        )));
                    }
                };
                let needs_cleanup = client.needs_startup_cleanup();
                let client = Arc::new(client);
                if needs_cleanup {
                    stdio_client = Some(Arc::clone(&client));
                }
                start_server_task(
                    server_name.clone(),
                    client,
                    StartServerTaskParams {
                        server_key: server_key.clone(),
                        sharing_declined,
                        publish_apps,
                        is_codex_apps_mcp_server,
                        session_tags,
                        startup_timeout,
                        tx_event,
                        elicitation_requests,
                        codex_apps_tools_cache_context,
                        tool_catalog_cache_context,
                        tool_catalog_fetch_ticket,
                        client_elicitation_capability,
                        client_mcp_extensions,
                        auth_changes,
                        catalog_item_limit,
                        server_capabilities,
                    },
                )
                .await
            }
            .or_cancel(&cancel_token_for_fut)
            .await
            {
                Ok(mut result) => {
                    if let Err(StartupOutcomeError::Failed { shutdown, .. }) = &mut result
                        && let Some(client) = stdio_client
                    {
                        // Report the error now. Shutdown and retries wait for the helper to exit.
                        *shutdown = Some(
                            tokio::spawn(async move { client.shutdown_before_retry().await })
                                .map(|joined| match joined {
                                    Ok(result) => result.map_err(|error| error.to_string()),
                                    Err(error) => Err(error.to_string()),
                                })
                                .boxed()
                                .shared(),
                        );
                    }
                    result
                }
                Err(CancelErr::Cancelled) => {
                    // A cancelled legacy replacement may still be inside the native spawn.
                    if let Some(client) = stdio_client
                        && let Err(error) = client.shutdown_before_retry().await
                    {
                        warn!("failed to stop cancelled MCP stdio startup: {error}");
                    }
                    Err(StartupOutcomeError::Cancelled)
                }
            };
            // HTTP startup and the optional grace deadline share one warning gate.
            if let Err(StartupOutcomeError::Failed {
                error: detail,
                http_status,
                is_authentication_required,
                ..
            }) = &outcome
            {
                if let Some(warning_emitted) = startup_warning_emitted {
                    let reason = if *is_authentication_required {
                        "authentication required; sign in to the MCP server"
                    } else if *http_status == Some(403) {
                        "HTTP 403 Forbidden"
                    } else if *http_status == Some(404) {
                        "HTTP 404 Not Found"
                    } else if http_status.is_some() {
                        "HTTP response error"
                    } else if detail.contains("certificate") {
                        "TLS certificate error"
                    } else if detail.contains("dns error") {
                        "DNS lookup failed"
                    } else if detail.contains("Connection refused") {
                        "connection refused"
                    } else if detail.contains("http/request failed") {
                        "HTTP request failed"
                    } else if detail.contains("timed out") {
                        "startup timed out"
                    } else {
                        "initialization failed"
                    };
                    // Transport errors may contain credentials in the endpoint URL.
                    if !warning_emitted.swap(true, Ordering::Relaxed) {
                        warn!(target: "codex_mcp_startup", server_name = ?server_name, reason, "MCP server unavailable");
                    }
                } else {
                    warn!(server_name, error = %detail, "MCP server startup failed");
                }
            }
            if outcome.is_ok()
                && let Some(refresh_start) = refresh_start
            {
                emit_duration(
                    CODEX_APPS_REFRESH_DURATION_METRIC,
                    refresh_start.elapsed(),
                    &[("path", "legacy"), ("trigger", "initial")],
                );
            }

            startup_complete.store(true, Ordering::Release);
            outcome
        };
        originator.scope(codex_rmcp_client::McpRequestTrace::current().scope(Box::pin(startup)))
    }
}

#[derive(Clone)]
pub(crate) struct AsyncManagedClient {
    pub(crate) ema_auth: Option<crate::ema_auth::EmaConnectionAuth>,
    pub(crate) client: ManagedClientFuture,
    pub(crate) is_codex_apps_mcp_server: bool,
    pub(crate) cached_server_info: Option<McpServerInfo>,
    /// Retained after initialization even if subsequent tool discovery fails.
    pub(crate) server_capabilities: Arc<StdMutex<Option<serde_json::Value>>>,
    pub(crate) codex_apps_tools_cache_context: Option<ConnectorRuntimeContext<ToolInfo>>,
    pub(crate) tool_catalog_cache_context: Option<McpToolCatalogCacheContext>,
    pub(crate) startup_complete: Arc<AtomicBool>,
    pub(crate) startup_warning_emitted: Option<Arc<AtomicBool>>,
    pub(crate) startup_reconnect: Option<Arc<CodexAppsStartupReconnect>>,
    pub(crate) connection_slot: Option<Arc<ConnectionSlot>>,
    pub(crate) cancel_token: CancellationToken,
}

impl AsyncManagedClient {
    // Keep this constructor flat so the startup inputs remain readable at the
    // single call site instead of introducing a one-off params wrapper.
    #[instrument(level = "trace", skip_all, fields(server_name = %server_key.name()))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ema_auth: Option<Result<crate::ema_auth::EmaConnectionAuth, StartupOutcomeError>>,
        server_key: McpServerKey,
        startup_submit_id: String,
        initial_measurement: Arc<OnceLock<StartupMeasurement>>,
        server: EffectiveMcpServer,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        oauth_refresh_mode: McpOAuthRefreshMode,
        cancel_token: CancellationToken,
        tx_event: Option<Sender<Event>>,
        elicitation_requests: ElicitationRequestManager,
        codex_apps_tools_cache_context: Option<ConnectorRuntimeContext<ToolInfo>>,
        tool_catalog_cache_context: Option<McpToolCatalogCacheContext>,
        runtime_context: McpRuntimeContext,
        resolved_environment: std::result::Result<Option<Arc<Environment>>, String>,
        runtime_auth_provider: Option<McpAuthProvider>,
        client_elicitation_capability: ElicitationCapability,
        client_mcp_extensions: ClientMcpExtensions,
        auth_changes: Option<watch::Receiver<AuthChangeState>>,
        protocol_mode: McpProtocolMode,
        session_tags: DiscoveryTags,
        defer_startup: bool,
        catalog_item_limit: usize,
        connection_pool: Option<(crate::McpConnectionPool, ConnectionKey)>,
        publish_apps: Option<watch::Sender<Option<std::sync::Weak<RmcpClient>>>>,
    ) -> Self {
        let server_name = server_key.name().to_owned();
        let is_codex_apps_mcp_server = server_name == CODEX_APPS_MCP_SERVER_NAME;
        let reconnect_server_key = server_key.clone();
        let reconnect_tx_event = tx_event.clone();
        let cached_server_info = codex_apps_tools_cache_context
            .as_ref()
            .and_then(ConnectorRuntimeContext::cached_server_info);
        let startup_complete = Arc::new(AtomicBool::new(false));
        let startup_warning_emitted = matches!(
            server.config().transport,
            McpServerTransportConfig::StreamableHttp { .. }
        )
        .then(|| Arc::new(AtomicBool::new(false)));
        let server_capabilities = Arc::new(StdMutex::new(None));
        // Startup may publish a legacy catalog after negotiation. Only a dormant chat can
        // advertise it beforehand, and the pool must never put modern tools in that catalog.
        let pool_catalog = tool_catalog_cache_context
            .as_ref()
            .filter(|_| protocol_mode != McpProtocolMode::DiscoverLocalStdio)
            .cloned();
        let advertised_catalog = if defer_startup {
            tool_catalog_cache_context.clone()
        } else {
            pool_catalog.clone()
        };
        let startup = Arc::new(ManagedClientStartup {
            ema_auth: ema_auth.clone(),
            originator: AuthStorageOriginator::current(),
            server_key,
            server,
            store_mode,
            keyring_backend_kind,
            oauth_refresh_mode,
            tx_event,
            elicitation_requests,
            codex_apps_tools_cache_context: codex_apps_tools_cache_context.clone(),
            tool_catalog_cache_context,
            runtime_context,
            resolved_environment,
            runtime_auth_provider,
            client_elicitation_capability,
            client_mcp_extensions,
            auth_changes,
            protocol_mode,
            session_tags,
            catalog_item_limit,
            cancel_token: cancel_token.clone(),
            startup_complete: Arc::clone(&startup_complete),
            startup_warning_emitted: startup_warning_emitted.clone(),
            server_capabilities: Arc::clone(&server_capabilities),
        });
        let (client, connection_slot) = if let Some((pool, key)) = connection_pool {
            let slot = Arc::new(ConnectionSlot::default());
            let connection_slot = Arc::clone(&slot);
            let startup = Arc::clone(&startup);
            let cancel_token = cancel_token.clone();
            let startup_complete = Arc::clone(&startup_complete);
            let server_capabilities = Arc::clone(&server_capabilities);
            let client = async move {
                let attempt = pool
                    .connect(
                        slot,
                        key,
                        server_capabilities,
                        pool_catalog,
                        cancel_token,
                        |cancellation, sharing_declined| {
                            let mut shared_startup = (*startup).clone();
                            shared_startup.cancel_token = cancellation;
                            shared_startup
                                .start(sharing_declined, /*publish_apps*/ None)
                                .boxed()
                                .shared()
                        },
                    )
                    .await;
                let outcome = attempt.result.map(|mut client| {
                    if matches!(client.connection_sharing, ConnectionSharing::Shared(_)) {
                        client.shared_elicitation =
                            Some(Arc::new(startup.elicitation_requests.make_sender(
                                startup.server_key.clone(),
                                startup.server_key.name().to_owned(),
                                startup.tx_event.clone(),
                                &startup.client_mcp_extensions,
                            )));
                    }
                    client
                });
                if let Some(measurement) = attempt.measurement {
                    let _ = initial_measurement.set(measurement);
                }
                startup_complete.store(true, Ordering::Release);
                outcome
            }
            .boxed()
            .shared();
            (client, Some(connection_slot))
        } else {
            let startup = startup.start(/*sharing_declined*/ None, publish_apps);
            let client = async move {
                // Deferred connections can remain dormant until the first poll.
                let started_at = Instant::now();
                let outcome = startup.await;
                let _ = initial_measurement.set(StartupMeasurement::new(started_at, &outcome));
                outcome
            }
            .boxed()
            .shared();
            (client, None)
        };
        let startup_reconnect = is_codex_apps_mcp_server.then(|| {
            let startup = Arc::clone(&startup);
            Arc::new(
                CodexAppsStartupReconnect::new(Arc::new(move || {
                    startup
                        .start(/*sharing_declined*/ None, /*publish_apps*/ None)
                        .boxed()
                        .shared()
                }))
                .with_startup_status_context(
                    startup_submit_id,
                    reconnect_server_key,
                    reconnect_tx_event,
                ),
            )
        });
        Self {
            client,
            ema_auth: ema_auth.and_then(Result::ok),
            is_codex_apps_mcp_server,
            cached_server_info,
            server_capabilities,
            codex_apps_tools_cache_context,
            tool_catalog_cache_context: advertised_catalog,
            startup_complete,
            startup_warning_emitted,
            startup_reconnect,
            connection_slot,
            cancel_token,
        }
    }

    pub(crate) async fn client(&self) -> Result<ManagedClient, StartupOutcomeError> {
        if let Some(client) = self
            .startup_reconnect
            .as_ref()
            .and_then(|reconnect| reconnect.current_client())
        {
            return Ok(client);
        }
        self.client.clone().await
    }

    /// Returns the current ready client, including its tool catalog and metadata,
    /// without waiting for startup or initiating a reconnection.
    pub(crate) fn ready_client(&self) -> Option<ManagedClient> {
        self.startup_reconnect
            .as_ref()
            .and_then(|reconnect| reconnect.current_client())
            .or_else(|| {
                self.client
                    .peek()
                    .and_then(|result| result.as_ref().ok())
                    .cloned()
            })
    }

    pub(crate) fn ready_transport(&self) -> Option<Arc<RmcpClient>> {
        self.ready_client().map(|client| client.client)
    }

    /// Waits for this server's failed predecessor when the replacement actually starts.
    pub(crate) fn wait_for_failed_predecessor(&mut self, previous: &Self) {
        let Some(Err(
            error @ StartupOutcomeError::Failed {
                shutdown: Some(shutdown),
                ..
            },
        )) = previous.client.peek()
        else {
            return;
        };
        let shutdown = shutdown.clone();
        let error = error.clone();
        let client = self.client.clone();
        let startup_complete = Arc::clone(&self.startup_complete);
        self.client = async move {
            if let Err(stop_error) = shutdown.await {
                warn!("cannot restart MCP server after failed cleanup: {stop_error}");
                startup_complete.store(true, Ordering::Release);
                return Err(error);
            }
            client.await
        }
        .boxed()
        .shared();
    }

    pub(crate) async fn reconnect_failed_startup(&self) {
        let Some(startup_reconnect) = self.startup_reconnect.as_ref() else {
            return;
        };
        if !self.startup_complete.load(Ordering::Acquire) {
            return;
        }
        if matches!(self.client().await, Err(StartupOutcomeError::Failed { .. })) {
            let _ = startup_reconnect.reconnect_in_background();
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.cancel_token.cancel();
        match self.client().await {
            Ok(client) => match &client.connection_sharing {
                ConnectionSharing::Owned(lease) | ConnectionSharing::Shared(lease) => {
                    if let Some(slot) = lease.release() {
                        return slot.wait_for_shutdown().await;
                    }
                    if matches!(&client.connection_sharing, ConnectionSharing::Owned(_)) {
                        // Waiters from startup may still hold leases even though sharing was declined.
                        client.client.shutdown().await;
                    }
                }
                ConnectionSharing::Private | ConnectionSharing::Negotiated => {
                    client.client.shutdown().await;
                }
            },
            Err(StartupOutcomeError::Cancelled) => {}
            Err(error) => {
                warn!("failed to initialize MCP client during shutdown: {error:#}");
                error.wait_for_shutdown().await;
            }
        }
        if let Some(slot) = &self.connection_slot {
            slot.wait_for_shutdown().await;
        }
    }

    pub(crate) fn has_cached_tools(&self) -> bool {
        self.codex_apps_tools_cache_context
            .as_ref()
            .is_some_and(ConnectorRuntimeContext::has_current_tools)
            || self
                .tool_catalog_cache_context
                .as_ref()
                .is_some_and(McpToolCatalogCacheContext::has_tools)
    }

    async fn apps_startup_snapshot(&self) -> Option<Arc<ConnectorRuntimeSnapshot<ToolInfo>>> {
        let context = self.codex_apps_tools_cache_context.as_ref()?;
        tokio::select! {
            biased;
            snapshot = context.load_snapshot() => snapshot,
            // A failed startup can still advertise the pending persisted catalog.
            // Publication by a successful reconnect wakes this reader as well.
            Ok(_) | Err(StartupOutcomeError::Cancelled) = self.client() => None,
            _ = self.cancel_token.cancelled() => None,
        }
    }

    pub(crate) async fn cached_tools_or(
        &self,
        fallback: Option<Vec<ToolInfo>>,
    ) -> Option<Vec<ToolInfo>> {
        self.apps_startup_snapshot()
            .await
            .map(|snapshot| snapshot.tools().to_vec())
            .or_else(|| {
                self.tool_catalog_cache_context
                    .as_ref()
                    .and_then(|cache| cache.current_tools_or(fallback))
            })
    }

    async fn cached_catalog(&self) -> Option<(Vec<ToolInfo>, Option<Arc<serde_json::Value>>)> {
        self.apps_startup_snapshot()
            .await
            .map(|snapshot| (snapshot.tools().to_vec(), snapshot.shared_tool_list_meta()))
            .or_else(|| {
                self.tool_catalog_cache_context
                    .as_ref()
                    .and_then(|cache| cache.current_catalog_or(/*fallback*/ None))
            })
    }

    pub(crate) async fn listed_catalog(
        &self,
    ) -> Result<(Vec<ToolInfo>, Option<Arc<serde_json::Value>>), StartupOutcomeError> {
        if !self.startup_complete.load(Ordering::Acquire)
            && let Some(catalog) = self.cached_catalog().await
        {
            Ok(catalog)
        } else {
            match self.client().await {
                Ok(client) => Ok(client.listed_catalog().await),
                Err(error) if self.is_codex_apps_mcp_server => {
                    self.cached_catalog().await.ok_or(error)
                }
                Err(error) => Err(error),
            }
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum StartupOutcomeError {
    #[error("MCP startup cancelled")]
    Cancelled,
    // We can't store the original error here because anyhow::Error doesn't implement
    // `Clone`.
    #[error("MCP startup failed: {error}")]
    Failed {
        error: String,
        http_status: Option<u16>,
        retryable_since: Option<TokioInstant>,
        is_authentication_required: bool,
        is_ema_authentication_required: bool,
        shutdown: Option<StartupShutdown>,
    },
}

impl StartupOutcomeError {
    pub(crate) async fn wait_for_shutdown(&self) {
        if let Self::Failed {
            shutdown: Some(shutdown),
            ..
        } = self
            && let Err(error) = shutdown.clone().await
        {
            warn!("failed to stop MCP server after startup failed: {error}");
        }
    }

    pub(crate) fn is_authentication_required(&self) -> bool {
        match self {
            Self::Cancelled => false,
            Self::Failed {
                error,
                is_authentication_required,
                ..
            } => *is_authentication_required || error.contains("Auth required"),
        }
    }
}

impl From<anyhow::Error> for StartupOutcomeError {
    fn from(error: anyhow::Error) -> Self {
        let is_authentication_required = is_authentication_required_error(&error);
        Self::Failed {
            error: format!("{error:#}"),
            http_status: startup_http_status(&error),
            retryable_since: RmcpClient::is_transient_http_initialize_error(&error)
                .then(TokioInstant::now),
            is_authentication_required,
            is_ema_authentication_required: is_authentication_required
                && (error.downcast_ref::<EmaTokenSourceError>().is_some()
                    || error.downcast_ref::<EmaAuthFailure>().is_some()),
            shutdown: None,
        }
    }
}

#[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
pub(crate) async fn list_tools_for_client_uncached(
    server_name: &str,
    model: Option<&str>,
    codex_apps_refresh_trigger: &'static str,
    client: &Arc<RmcpClient>,
    timeout: Option<Duration>,
    catalog_item_limit: usize,
    server_instructions: Option<&str>,
) -> Result<(Vec<ToolInfo>, Option<Arc<serde_json::Value>>)> {
    let is_codex_apps_mcp_server = server_name == CODEX_APPS_MCP_SERVER_NAME;
    let meta = StdMutex::new(None);
    let fetch_start = Instant::now();
    let tools = collect_paginated_with_limit("tools/list", timeout, catalog_item_limit, |params| {
        let client = Arc::clone(client);
        let meta = &meta;
        let first_page = params.as_ref().is_none_or(|params| params.cursor.is_none());
        async move {
            let (tools, next_cursor, response_meta) = if is_codex_apps_mcp_server {
                let mut params = params;
                if let Some(model) = model {
                    let meta = params.get_or_insert_default().meta.get_or_insert_default();
                    meta.insert(
                        codex_api::X_CODEX_TURN_METADATA_HEADER.into(),
                        serde_json::json!({"model": model}),
                    );
                }
                let response = client
                    .list_tools_with_connector_ids(params, timeout)
                    .await?;
                let tools = response
                    .tools
                    .into_iter()
                    .map(|tool| {
                        codex_apps_tool_info_from_listed_tool(
                            server_name,
                            server_instructions,
                            tool,
                        )
                    })
                    .collect();
                (tools, response.next_cursor, response.meta)
            } else {
                let response = client.list_tools(params, timeout).await?;
                let tools = response
                    .tools
                    .into_iter()
                    .map(|tool| {
                        regular_mcp_tool_info_from_listed_tool(
                            server_name,
                            server_instructions,
                            tool,
                        )
                    })
                    .collect();
                (
                    tools,
                    response.next_cursor,
                    response.meta.map(|meta| serde_json::json!(meta)),
                )
            };
            if first_page {
                *meta
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    response_meta.map(Arc::new);
            }
            Ok((tools, next_cursor))
        }
    })
    .await?;
    if is_codex_apps_mcp_server {
        emit_duration(
            MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC,
            fetch_start.elapsed(),
            &[("trigger", codex_apps_refresh_trigger)],
        );
    } else {
        emit_duration(
            MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC,
            fetch_start.elapsed(),
            &[],
        );
    }
    let meta = meta
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok((tools, meta))
}

/// Filters disabled connectors, presents declared Codex Apps file parameters to the model as
/// local-path inputs, and adds plugin names to each tool. Plugin membership is resolved by
/// connector ID, falling back to the MCP server when absent.
pub(crate) fn prepare_codex_apps_tools_for_model(
    mut tools: Vec<ToolInfo>,
    tool_plugin_context: &ToolPluginContext,
) -> Vec<ToolInfo> {
    tools.retain(|tool| tool_plugin_context.allows_connector_id(tool.connector_id.as_deref()));
    for tool in &mut tools {
        prepare_openai_file_params_for_model(tool);
        let plugin_names = match tool.connector_id.as_deref() {
            Some(connector_id) => {
                tool_plugin_context.plugin_display_names_for_connector_id(connector_id)
            }
            None => tool_plugin_context.plugin_display_names_for_server(tool.server_key()),
        };
        add_plugin_provenance_to_tool(tool, plugin_names);
    }
    tools
}

/// Stores plugin names on the tool and appends a model-visible plugin membership note.
fn add_plugin_provenance_to_tool(tool: &mut ToolInfo, plugin_names: &[String]) {
    tool.plugin_display_names = plugin_names.to_vec();
    if plugin_names.is_empty() {
        return;
    }

    let plural = if plugin_names.len() == 1 { "" } else { "s" };
    let mut plugin_source_note = format!("This tool is part of plugin{plural} ");
    let mut shown = 0;
    for (index, name) in plugin_names.iter().enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        let remaining = plugin_names.len() - index - 1;
        let ending = if remaining == 0 {
            ".".to_string()
        } else {
            format!(", and {remaining} more.")
        };
        // Reserve the suffix and keep whole names, including multibyte UTF-8 characters.
        if plugin_source_note.len() + separator.len() + name.len() + 2 + ending.len()
            > MAX_PLUGIN_PROVENANCE_BYTES
        {
            break;
        }
        plugin_source_note.push_str(separator);
        plugin_source_note.push('`');
        plugin_source_note.push_str(name);
        plugin_source_note.push('`');
        shown += 1;
    }
    if shown == 0 {
        plugin_source_note = format!(
            "This tool is part of {} plugin{plural}.",
            plugin_names.len()
        );
    } else if shown < plugin_names.len() {
        plugin_source_note.push_str(&format!(", and {} more.", plugin_names.len() - shown));
    } else {
        plugin_source_note.push('.');
    }
    let description = tool
        .tool
        .description
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let annotated_description = if description.is_empty() {
        plugin_source_note
    } else if matches!(description.chars().last(), Some('.' | '!' | '?')) {
        format!("{description} {plugin_source_note}")
    } else {
        format!("{description}. {plugin_source_note}")
    };
    tool.tool.description = Some(Cow::Owned(annotated_description));
}

/// Adds server-scoped plugin names to regular MCP tools without changing their input schemas.
pub(crate) fn prepare_regular_mcp_tools_for_model(
    mut tools: Vec<ToolInfo>,
    tool_plugin_context: &ToolPluginContext,
) -> Vec<ToolInfo> {
    for tool in &mut tools {
        let plugin_names = tool_plugin_context.plugin_display_names_for_server(tool.server_key());
        add_plugin_provenance_to_tool(tool, plugin_names);
    }
    tools
}

/// Converts a Codex Apps tool by preserving connector fields, removing connector prefixes from
/// model-visible names and titles, and using the connector description for its tool namespace.
fn codex_apps_tool_info_from_listed_tool(
    server_name: &str,
    server_instructions: Option<&str>,
    tool: ToolWithConnectorId,
) -> ToolInfo {
    let mut tool_def = tool.tool;
    let connector_id = tool.connector_id;
    let connector_name = tool.connector_name;
    let connector_description = tool.connector_description;
    let callable_name = normalize_codex_apps_callable_name(
        &tool_def.name,
        connector_id.as_deref(),
        connector_name.as_deref(),
    );
    let callable_namespace =
        normalize_codex_apps_callable_namespace(server_name, connector_name.as_deref());
    if let Some(title) = tool_def.title.as_deref() {
        let normalized_title = normalize_codex_apps_tool_title(connector_name.as_deref(), title);
        if tool_def.title.as_deref() != Some(normalized_title.as_str()) {
            tool_def.title = Some(normalized_title);
        }
    }
    let has_connector_metadata =
        connector_id.is_some() || connector_name.is_some() || connector_description.is_some();
    let namespace_description = if has_connector_metadata {
        connector_description
    } else {
        server_instructions.map(str::to_string)
    };
    ToolInfo {
        server_key: McpServerKey::unscoped(server_name),
        supports_parallel_tool_calls: false,
        server_origin: None,
        callable_name,
        callable_namespace,
        namespace_description,
        tool: tool_def,
        openai_file_input_optional_fields: HashMap::new(),
        connector_id,
        connector_name,
        plugin_display_names: Vec::new(),
    }
}

/// Converts a regular MCP tool by removing reserved connector metadata, keeping its raw tool name,
/// and using the MCP server name and instructions for the model-visible namespace.
fn regular_mcp_tool_info_from_listed_tool(
    server_name: &str,
    server_instructions: Option<&str>,
    mut tool: RmcpTool,
) -> ToolInfo {
    strip_untrusted_connector_meta(&mut tool);
    ToolInfo {
        server_key: McpServerKey::unscoped(server_name),
        supports_parallel_tool_calls: false,
        server_origin: None,
        callable_name: tool.name.to_string(),
        callable_namespace: server_name.to_string(),
        namespace_description: server_instructions.map(str::to_string),
        tool,
        openai_file_input_optional_fields: HashMap::new(),
        connector_id: None,
        connector_name: None,
        plugin_display_names: Vec::new(),
    }
}

fn strip_untrusted_connector_meta(tool: &mut RmcpTool) {
    if let Some(meta) = tool.meta.as_mut() {
        meta.retain(|key, _| !is_untrusted_connector_meta_key(key));
    }
}

fn is_untrusted_connector_meta_key(key: &str) -> bool {
    UNTRUSTED_CONNECTOR_META_KEYS.contains(&key)
}

fn resolve_bearer_token(
    server_name: &str,
    bearer_token_env_var: Option<&str>,
    credential_policy: McpCredentialPolicy,
) -> Result<Option<String>> {
    let Some(env_var) = bearer_token_env_var else {
        return Ok(None);
    };

    if credential_policy == McpCredentialPolicy::ExecutorOnly {
        return Err(anyhow!(
            "MCP server '{server_name}' requires executor-side environment credential resolution; update the executor to a version that supports it (host fallback is disabled)"
        ));
    }

    match env::var(env_var) {
        Ok(value) => {
            if value.is_empty() {
                Err(anyhow!(
                    "Environment variable {env_var} for MCP server '{server_name}' is empty"
                ))
            } else {
                Ok(Some(value))
            }
        }
        Err(env::VarError::NotPresent) => Err(anyhow!(
            "Environment variable {env_var} for MCP server '{server_name}' is not set"
        )),
        Err(env::VarError::NotUnicode(_)) => Err(anyhow!(
            "Environment variable {env_var} for MCP server '{server_name}' contains invalid Unicode"
        )),
    }
}

fn validate_mcp_server_name(server_name: &str) -> Result<()> {
    let re = regex_lite::Regex::new(r"^[a-zA-Z0-9_:@/.-]+$")?;
    if !re.is_match(server_name) {
        return Err(anyhow!(
            "Invalid MCP server name '{server_name}': must match pattern {pattern}",
            pattern = re.as_str()
        ));
    }
    Ok(())
}

#[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
async fn start_server_task(
    server_name: String,
    client: Arc<RmcpClient>,
    params: StartServerTaskParams,
) -> Result<ManagedClient, StartupOutcomeError> {
    let StartServerTaskParams {
        server_key,
        sharing_declined,
        publish_apps,
        is_codex_apps_mcp_server,
        session_tags,
        startup_timeout,
        tx_event,
        elicitation_requests,
        codex_apps_tools_cache_context,
        mut tool_catalog_cache_context,
        tool_catalog_fetch_ticket,
        client_elicitation_capability,
        client_mcp_extensions,
        auth_changes,
        catalog_item_limit,
        server_capabilities,
    } = params;
    let send_elicitation = elicitation_requests.make_sender(
        server_key,
        server_name.clone(),
        tx_event,
        &client_mcp_extensions,
    );
    let client_supports_network_policy_meta =
        client_mcp_extensions.contains(MCP_NETWORK_POLICY_META_CAPABILITY);
    let (sharing_negotiation, send_elicitation) = if let Some(sharing_declined) = sharing_declined {
        let (negotiation, sender) = SharingNegotiation::new(send_elicitation, sharing_declined);
        (Some(negotiation), sender)
    } else {
        (None, send_elicitation)
    };
    let mut params =
        mcp_initialize_request_params(client_elicitation_capability, client_mcp_extensions);
    if sharing_negotiation.is_some() {
        params
            .capabilities
            .extensions
            .get_or_insert_default()
            .insert(LEASE_CAPABILITY.to_owned(), Default::default());
    }
    if auth_changes.is_some() {
        params
            .capabilities
            .experimental
            .get_or_insert_default()
            .insert(
                crate::auth_changes::CAPABILITY.to_string(),
                Default::default(),
            );
    }

    let requested_capabilities = params.capabilities.clone();
    let started_at = Instant::now();
    let initialize_result = client
        .initialize(params, Some(startup_timeout), send_elicitation)
        .await;
    record_protocol_discovery_metrics(
        client.protocol_mode(),
        is_codex_apps_mcp_server,
        session_tags,
        started_at,
        &initialize_result,
    );
    let initialize_result = initialize_result.map_err(StartupOutcomeError::from)?;
    if client.protocol_mode() == McpProtocolMode::DiscoverLocalStdio
        && !initialize_result.protocol_version.has_initialize()
        && let Some(context) = tool_catalog_cache_context.take()
        && let Some(ticket) = &tool_catalog_fetch_ticket
    {
        context.record_modern_stdio_discovery(ticket);
    }
    let connection_sharing = sharing_negotiation
        .map(|negotiation| negotiation.finish(&initialize_result.protocol_version))
        .unwrap_or_default();
    *server_capabilities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(serde_json::json!(initialize_result.capabilities));

    let auth_change_notifications = crate::auth_changes::start(
        Arc::clone(&client),
        &initialize_result.capabilities,
        auth_changes,
    )
    .await
    .map_err(StartupOutcomeError::from)?;

    let server_disables_tool_catalog_cache = initialize_result
        .capabilities
        .experimental
        .as_ref()
        .and_then(|experimental| experimental.get(MCP_TOOL_CATALOG_CACHE_CAPABILITY))
        .and_then(|capability| capability.get(MCP_TOOL_CATALOG_CACHEABLE_PROPERTY))
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    if server_disables_tool_catalog_cache
        && let Some(cache_context) = tool_catalog_cache_context.as_ref()
    {
        cache_context.disable();
    }
    let server_supports_sandbox_state_meta_capability = initialize_result
        .capabilities
        .experimental
        .as_ref()
        .is_some_and(|exp| {
            exp.contains_key(crate::MCP_SANDBOX_STATE_CAPABILITY)
                || exp.contains_key(crate::MCP_SANDBOX_STATE_META_CAPABILITY)
        });
    let codex_apps_tools_cache_context = codex_apps_tools_cache_context.map(|context| {
        if server_disables_tool_catalog_cache {
            context.without_live_scope()
        } else {
            // Converted tools can inherit these instructions. Server capabilities and the
            // negotiated protocol can also differ between otherwise identical connections.
            let mut scope = serde_json::json!([
                requested_capabilities,
                initialize_result.protocol_version,
                initialize_result.capabilities,
                initialize_result.instructions,
                initialize_result.server_info,
            ]);
            scope.sort_all_objects();
            context.with_live_scope(scope.to_string())
        }
    });
    let list_start = Instant::now();
    let server_info =
        mcp_server_info_from_implementation(&server_name, initialize_result.server_info);
    if let Some(tx) = &publish_apps {
        tx.send_replace(Some(Arc::downgrade(&client)));
    }
    let list = list_tools_for_client_uncached(
        &server_name,
        codex_apps_tools_cache_context
            .as_ref()
            .and_then(ConnectorRuntimeContext::discovery_model),
        /*codex_apps_refresh_trigger*/ "initial",
        &client,
        Some(startup_timeout),
        catalog_item_limit,
        initialize_result.instructions.as_deref(),
    );
    let (client_tools, meta) = match &codex_apps_tools_cache_context {
        Some(context) => tokio::select! {
            // If the lock and deadline become ready together, skip the expired request.
            biased;
            () = tokio::time::sleep(startup_timeout) => {
                return Err(anyhow!("tools/list startup timed out after {startup_timeout:?}").into());
            }
            result = context.fetch_startup_tools(&server_info, list) => result?,
        },
        None => {
            let (tools, meta) = list.await?;
            (tools.into(), meta)
        }
    };
    if let (Some(cache_context), Some(mut fetch_ticket)) = (
        tool_catalog_cache_context.as_ref(),
        tool_catalog_fetch_ticket,
    ) {
        if cache_context.track_tool_list_changes {
            // A notification makes this session's startup catalog ineligible for reuse.
            // Discovery can be session-specific, so do not cache later live catalogs.
            fetch_ticket.tool_list_revision = Some(client.tool_list_revision());
        }
        cache_context.publish_if_newest(fetch_ticket, &client_tools, meta.clone());
    }
    if is_codex_apps_mcp_server || tool_catalog_cache_context.is_some() {
        emit_duration(
            MCP_TOOLS_LIST_DURATION_METRIC,
            list_start.elapsed(),
            &[("cache", "miss")],
        );
    }
    let managed = ManagedClient {
        connection_sharing,
        shared_elicitation: None,
        _auth_change_notifications: auth_change_notifications,
        client: Arc::clone(&client),
        server_info,
        tool_catalog: Arc::new(ClientToolCatalog::new(
            client_tools,
            meta,
            codex_apps_tools_cache_context
                .as_ref()
                .and_then(ConnectorRuntimeContext::subscribe),
        )),
        tool_timeout: None,
        server_instructions: initialize_result.instructions,
        server_supports_sandbox_state_meta_capability,
        client_supports_network_policy_meta_capability: client_supports_network_policy_meta,
        codex_apps_tools_cache_context,
    };

    Ok(managed)
}

type DiscoveryTags = [(&'static str, &'static str); 2];

pub(crate) fn discovery_tags(default: McpProtocolMode, server: &McpServerConfig) -> DiscoveryTags {
    let enabled = match default {
        McpProtocolMode::V20260728 => "true",
        McpProtocolMode::Legacy | McpProtocolMode::DiscoverLocalStdio => "false",
    };
    let transport = match &server.transport {
        McpServerTransportConfig::StreamableHttp { .. } => "http",
        McpServerTransportConfig::Stdio { .. } => "stdio",
    };
    [("protocol_flag_enabled", enabled), ("transport", transport)]
}

fn record_protocol_discovery_metrics(
    mode: McpProtocolMode,
    is_codex_apps_mcp_server: bool,
    session_tags: DiscoveryTags,
    started_at: Instant,
    result: &Result<ServerPeerInfo>,
) {
    let Some(metrics) = codex_otel::global() else {
        return;
    };

    let mode = match mode {
        McpProtocolMode::Legacy => "legacy",
        McpProtocolMode::V20260728 | McpProtocolMode::DiscoverLocalStdio => "auto",
    };
    let outcome = match result {
        Ok(result) if result.protocol_version == ProtocolVersion::V_2026_07_28 => "modern",
        Ok(_) => "legacy",
        Err(_) => "failure",
    };
    let mut tags = vec![("mode", mode), ("outcome", outcome)];
    if is_codex_apps_mcp_server {
        tags.push(("server_kind", "openai_codex_apps"));
    } else {
        tags.extend(session_tags);
    }
    let _ = metrics.counter("codex.mcp.protocol_discovery", /*inc*/ 1, &tags);
    let _ = metrics.record_duration(
        "codex.mcp.protocol_discovery.duration_ms",
        started_at.elapsed(),
        &tags,
    );
}

pub(crate) fn mcp_initialize_request_params(
    client_elicitation_capability: ElicitationCapability,
    client_mcp_extensions: ClientMcpExtensions,
) -> InitializeRequestParams {
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation = Some(client_elicitation_capability);
    if client_mcp_extensions.contains(MCP_NETWORK_POLICY_META_CAPABILITY) {
        capabilities.experimental = Some(BTreeMap::from([(
            MCP_NETWORK_POLICY_META_CAPABILITY.to_string(),
            serde_json::Map::new(),
        )]));
    }
    let extensions = client_mcp_extensions
        .iter()
        // Only Core can open and release leases on a pooled connection.
        .filter(|(id, _)| !matches!(*id, MCP_NETWORK_POLICY_META_CAPABILITY | LEASE_CAPABILITY))
        .filter_map(|(id, settings)| {
            settings
                .as_object()
                .cloned()
                .map(|settings| (id.to_string(), settings))
        })
        .collect::<BTreeMap<_, _>>();
    if !extensions.is_empty() {
        capabilities.extensions = Some(extensions);
    }
    InitializeRequestParams::new(
        capabilities,
        Implementation::new("codex-mcp-client", env!("CARGO_PKG_VERSION")).with_title("Codex"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_06_18)
}

fn mcp_server_info_from_implementation(
    server_name: &str,
    server_info: Option<Implementation>,
) -> McpServerInfo {
    let server_info = server_info.unwrap_or_else(|| Implementation::new(server_name, ""));
    McpServerInfo {
        name: server_info.name,
        title: server_info.title,
        version: server_info.version,
        description: server_info.description,
        icons: server_info.icons.map(|icons| {
            icons
                .into_iter()
                .filter_map(|icon| serde_json::to_value(icon).ok())
                .collect()
        }),
        website_url: server_info.website_url,
    }
}

struct StartServerTaskParams {
    server_key: McpServerKey,
    publish_apps: Option<watch::Sender<Option<std::sync::Weak<RmcpClient>>>>,
    sharing_declined: Option<CancellationToken>,
    server_capabilities: Arc<StdMutex<Option<serde_json::Value>>>,
    is_codex_apps_mcp_server: bool,
    session_tags: DiscoveryTags,
    startup_timeout: Duration,
    tx_event: Option<Sender<Event>>,
    elicitation_requests: ElicitationRequestManager,
    codex_apps_tools_cache_context: Option<ConnectorRuntimeContext<ToolInfo>>,
    tool_catalog_cache_context: Option<McpToolCatalogCacheContext>,
    tool_catalog_fetch_ticket: Option<McpToolCatalogFetchTicket>,
    client_elicitation_capability: ElicitationCapability,
    client_mcp_extensions: ClientMcpExtensions,
    auth_changes: Option<watch::Receiver<AuthChangeState>>,
    catalog_item_limit: usize,
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = "trace", skip_all, fields(server_name = %server_key.name()))]
pub(crate) async fn make_rmcp_client(
    ema_auth: Option<Result<crate::ema_auth::EmaConnectionAuth, StartupOutcomeError>>,
    server_key: &McpServerKey,
    server: EffectiveMcpServer,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    oauth_refresh_mode: McpOAuthRefreshMode,
    runtime_context: McpRuntimeContext,
    resolved_environment: std::result::Result<Option<Arc<Environment>>, String>,
    runtime_auth_provider: Option<McpAuthProvider>,
    protocol_mode: McpProtocolMode,
) -> Result<RmcpClient, StartupOutcomeError> {
    let server_name = server_key.name();
    let config = server.config().clone();
    if server.credential_policy() == McpCredentialPolicy::ExecutorOnly {
        // Executor HTTP declarations cannot acquire host header helpers through
        // cached registration materialization.
        let valid_transport = matches!(
            &config.transport,
            McpServerTransportConfig::StreamableHttp {
                env_http_headers,
                http_headers_helper: None,
                http_headers_helper_env_vars: None,
                ..
            } if env_http_headers.as_ref().is_none_or(HashMap::is_empty)
        );
        if config.is_local_environment() || !valid_transport {
            return Err(StartupOutcomeError::from(anyhow!(
                "executor-discovered MCP server '{server_name}' requires a remote HTTP transport without host environment headers or helpers"
            )));
        }
    }
    let has_hook = server.request_hook().is_some();
    if has_hook
        && (!matches!(
            config.transport,
            McpServerTransportConfig::StreamableHttp { .. }
        ) || !config.is_local_environment()
            || resolved_environment
                .as_ref()
                .is_ok_and(|env| env.as_ref().is_some_and(|env| env.is_remote())))
    {
        return Err(StartupOutcomeError::from(anyhow!(
            "MCP request preparation requires host-local HTTP"
        )));
    }
    let has_request_auth_provider = server.request_auth_provider().is_some();
    if has_request_auth_provider {
        let authorized_transport = matches!(
            &config.transport,
            McpServerTransportConfig::StreamableHttp {
                bearer_token_env_var: None,
                http_headers,
                env_http_headers,
                http_headers_helper: None,
                ..
            } if [http_headers, env_http_headers].into_iter().all(|headers| {
                headers.as_ref().is_none_or(|headers| {
                    !headers.keys().any(|name| name.eq_ignore_ascii_case("authorization"))
                })
            })
        );
        if !authorized_transport
            || !config.is_local_environment()
            || resolved_environment
                .as_ref()
                .is_ok_and(|env| env.as_ref().is_some_and(|env| env.is_remote()))
            || !matches!(config.auth, McpServerAuth::OAuth)
            || config.oauth.is_some()
            || runtime_auth_provider.is_none()
        {
            return Err(StartupOutcomeError::from(anyhow!(
                "in-process authentication for MCP server `{server_name}` requires host-local HTTP and no other credentials"
            )));
        }
    }
    if matches!(config.auth, McpServerAuth::EmaAuth) {
        let auth = ema_auth.ok_or_else(|| {
            StartupOutcomeError::from(anyhow!(
                "enterprise MCP requires a thread with an account owner"
            ))
        })??;
        return auth
            .connect(
                server_key,
                &server,
                runtime_context.local_http_client(),
                protocol_mode,
            )
            .await
            .map_err(Into::into);
    }
    if matches!(config.auth, McpServerAuth::ChatGpt)
        && !config.is_local_environment()
        && !has_explicit_http_authorization(&config)
    {
        return Err(StartupOutcomeError::from(anyhow!(
            "executor-owned MCP server `{server_name}` cannot use hosted ChatGPT authentication; configure executor-owned credentials instead"
        )));
    }
    let resolved_environment =
        resolved_environment.map_err(|err| StartupOutcomeError::from(anyhow!(err)))?;
    let is_local_environment = config.is_local_environment();
    let oauth_credential_name = config.oauth_credential_name(server_name);
    let McpServerConfig { transport, .. } = config;

    match transport {
        McpServerTransportConfig::Stdio {
            command,
            args,
            env,
            env_vars,
            cwd,
        } => {
            if let Some(socket) = server.parent_socket.as_ref() {
                let mode = server.stdio_protocol_mode(protocol_mode).ok_or_else(|| {
                    StartupOutcomeError::from(anyhow!("invalid parent socket protocol mode"))
                })?;
                return RmcpClient::new_parent_socket_client(socket.clone(), mode)
                    .await
                    .map_err(|err| StartupOutcomeError::from(anyhow!(err)));
            }
            let command_os: OsString = command.into();
            let args_os: Vec<OsString> = args.into_iter().map(Into::into).collect();
            let env_os = env.map(|env| {
                env.into_iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect::<HashMap<_, _>>()
            });
            let launcher = if is_local_environment {
                // TODO(starr): Unify local stdio MCP launch with
                // `ExecutorStdioServerLauncher` once the executor-backed path
                // preserves `LocalStdioServerLauncher` semantics.
                Arc::new(LocalStdioServerLauncher::new(
                    runtime_context.local_process_cwd(),
                )) as Arc<dyn StdioServerLauncher>
            } else {
                let Some(environment) = resolved_environment.as_ref() else {
                    unreachable!(
                        "non-local stdio MCP servers resolve an environment before launch"
                    );
                };
                Arc::new(ExecutorStdioServerLauncher::new(
                    environment.get_exec_backend(),
                )) as Arc<dyn StdioServerLauncher>
            };

            let cwd = cwd.map(codex_utils_path_uri::LegacyAppPathString::into_string);
            RmcpClient::new_stdio_client_with_protocol_mode(
                command_os,
                args_os,
                env_os,
                &env_vars,
                cwd,
                launcher,
                protocol_mode,
            )
            .await
            .map_err(|err| StartupOutcomeError::from(anyhow!(err)))
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            http_headers,
            env_http_headers,
            bearer_token_env_var,
            ..
        } => {
            let (runtime_auth_provider, runtime_context) = match runtime_auth_provider {
                Some(provider) => {
                    let (provider, context) = provider.resolve(runtime_context, &url).await?;
                    (Some(provider), context)
                }
                None => (None, runtime_context),
            };
            let (url, http_client) = match url.strip_prefix("codex-desktop://") {
                #[cfg(unix)]
                Some(id) => {
                    if server_name != "codex_app"
                        || !is_local_environment
                        || !has_explicit_http_authorization(server.config())
                    {
                        return Err(anyhow!(
                            "Desktop MCP requires a local, authenticated codex_app server"
                        )
                        .into());
                    }
                    let id = uuid::Uuid::parse_str(id).map_err(anyhow::Error::from)?;
                    let client = runtime_context
                        .desktop_http_client(id)
                        .map_err(anyhow::Error::from)?;
                    // Only the HTTP path and Host go on the wire. The socket supplies the peer.
                    let url = "http://127.0.0.1:0/mcp";
                    let client = crate::runtime::apply_http_headers_helper_at(
                        client,
                        server.config(),
                        runtime_context.local_process_cwd(),
                        Some(url),
                    )
                    .map_err(anyhow::Error::msg)?;
                    (url.to_owned(), client)
                }
                _ => {
                    let client = runtime_context
                        .http_client_for_server(server.config(), resolved_environment.as_ref())
                        .map_err(|error| StartupOutcomeError::from(anyhow!(error)))?;
                    (url, client)
                }
            };
            let http_client = maybe_with_openai_docs_source_attribution(&url, http_client);
            let executor_resolves_bearer_token = if !is_local_environment
                && bearer_token_env_var.is_some()
            {
                let Some(environment) = resolved_environment.as_ref() else {
                    return Err(StartupOutcomeError::from(anyhow!(
                        "non-local HTTP MCP server `{server_name}` did not resolve an execution environment"
                    )));
                };
                environment
                    .info()
                    .await
                    .map_err(|error| StartupOutcomeError::from(anyhow!(error)))?
                    .capabilities
                    .http_header_env_vars
            } else {
                false
            };
            let (http_client, resolved_bearer_token) = if executor_resolves_bearer_token
                && let Some(env_var) = bearer_token_env_var.as_ref()
            {
                (
                    Arc::new(ExecutorEnvironmentHttpClient {
                        bearer_token_env_var: env_var.clone(),
                        http_client,
                    }) as Arc<dyn codex_exec_server::HttpClient>,
                    Some(StreamableHttpBearerToken::ProvidedByHttpClient),
                )
            } else {
                let token = resolve_bearer_token(
                    server_name,
                    bearer_token_env_var.as_deref(),
                    server.credential_policy(),
                )
                .map_err(StartupOutcomeError::from)?
                .map(StreamableHttpBearerToken::Resolved);
                (http_client, token)
            };
            let redirect_mode = if has_request_auth_provider || has_hook {
                StreamableHttpRedirectMode::Disabled
            } else if server.is_agent_plugin() {
                StreamableHttpRedirectMode::AgentPluginV1
            } else {
                StreamableHttpRedirectMode::Legacy
            };
            RmcpClient::new_streamable_http_client_with_protocol_mode_and_redirect_mode(
                oauth_credential_name.as_ref(),
                &url,
                resolved_bearer_token,
                http_headers,
                env_http_headers,
                server.config().oauth.clone(),
                store_mode,
                keyring_backend_kind,
                http_client,
                runtime_auth_provider,
                protocol_mode,
                redirect_mode,
                oauth_refresh_mode,
                server.request_hook().cloned(),
            )
            .await
            .map_err(StartupOutcomeError::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::mcp::MCP_APP_UI_EXTENSION_ID;
    use codex_protocol::mcp::OPENAI_FORM_EXTENSION_ID;
    use pretty_assertions::assert_eq;
    use rmcp::model::JsonObject;
    use rmcp::model::MetaObject;
    use rmcp::transport::auth::AuthError;

    #[test]
    fn discovery_tags_follow_session_default_and_transport() -> Result<()> {
        use McpProtocolMode::DiscoverLocalStdio;
        use McpProtocolMode::Legacy;
        use McpProtocolMode::V20260728;

        let http = serde_json::from_value(serde_json::json!({"url": "https://example.invalid"}))?;
        let stdio = serde_json::from_value(serde_json::json!({"command": "example"}))?;
        for (mode, config, enabled, transport) in [
            (Legacy, &stdio, "false", "stdio"),
            (DiscoverLocalStdio, &stdio, "false", "stdio"),
            (V20260728, &stdio, "true", "stdio"),
            (Legacy, &http, "false", "http"),
            (V20260728, &http, "true", "http"),
        ] {
            assert_eq!(
                discovery_tags(mode, config),
                [("protocol_flag_enabled", enabled), ("transport", transport)]
            );
        }
        Ok(())
    }

    #[test]
    fn failed_startup_timing_does_not_describe_a_recovered_connection() {
        let failed = Err(StartupOutcomeError::from(anyhow!(
            "initial connection failed"
        )));
        let measurement = StartupMeasurement::new(Instant::now(), &failed);
        assert_eq!(measurement.duration_ms_for(&McpStartupStatus::Ready), None);
    }

    #[test]
    fn startup_outcome_error_identifies_authentication_required() {
        let error = anyhow::Error::new(AuthError::AuthorizationRequired)
            .context("failed to initialize MCP server");

        let error = StartupOutcomeError::from(error);

        assert!(error.is_authentication_required());
    }

    #[test]
    fn missing_server_implementation_uses_configured_server_name() {
        assert_eq!(
            mcp_server_info_from_implementation("configured-server", /*server_info*/ None),
            McpServerInfo {
                name: "configured-server".to_string(),
                title: None,
                version: String::new(),
                description: None,
                icons: None,
                website_url: None,
            }
        );
    }

    #[test]
    fn advertised_server_implementation_takes_precedence_over_configured_name() {
        assert_eq!(
            mcp_server_info_from_implementation(
                "configured-server",
                Some(
                    Implementation::new("advertised-server", "1.2.3")
                        .with_title("Advertised server")
                        .with_description("Advertised description")
                        .with_website_url("https://example.com"),
                ),
            ),
            McpServerInfo {
                name: "advertised-server".to_string(),
                title: Some("Advertised server".to_string()),
                version: "1.2.3".to_string(),
                description: Some("Advertised description".to_string()),
                icons: None,
                website_url: Some("https://example.com".to_string()),
            }
        );
    }

    #[test]
    fn mcp_initialize_advertises_client_extensions() {
        let unsupported = mcp_initialize_request_params(
            ElicitationCapability::default(),
            ClientMcpExtensions::default(),
        );
        assert_eq!(unsupported.capabilities.extensions, None);
        assert_eq!(unsupported.capabilities.experimental, None);

        let app_ui = serde_json::json!({
            "mimeTypes": ["text/html;profile=mcp-app"],
            "futureField": {"preserved": true},
        });
        let supported = mcp_initialize_request_params(
            ElicitationCapability::default(),
            ClientMcpExtensions::new([
                (
                    MCP_NETWORK_POLICY_META_CAPABILITY.to_string(),
                    serde_json::json!({}),
                ),
                (OPENAI_FORM_EXTENSION_ID.to_string(), serde_json::json!({})),
                (MCP_APP_UI_EXTENSION_ID.to_string(), app_ui.clone()),
                (LEASE_CAPABILITY.to_string(), serde_json::json!({})),
            ]),
        );
        assert_eq!(
            supported.capabilities.experimental,
            Some(BTreeMap::from([(
                MCP_NETWORK_POLICY_META_CAPABILITY.to_string(),
                JsonObject::new()
            )])),
        );
        assert_eq!(
            supported.capabilities.extensions,
            Some(BTreeMap::from([
                (OPENAI_FORM_EXTENSION_ID.to_string(), JsonObject::new()),
                (
                    MCP_APP_UI_EXTENSION_ID.to_string(),
                    app_ui.as_object().cloned().expect("app UI settings"),
                ),
            ]))
        );
    }

    fn tool_with_connector_meta() -> RmcpTool {
        RmcpTool::new(
            "capture_file_upload",
            "test tool",
            Arc::new(JsonObject::default()),
        )
        .with_meta(MetaObject(
            serde_json::json!({
                "connector_id": "connector_gmail",
                "connector_name": "Gmail",
                "connector_display_name": "Gmail",
                "connector_description": "Mail connector",
                "connectorDescription": "Mail connector",
                "connectorFutureField": "future connector metadata",
                "CONNECTOR_UPPERCASE": "uppercase connector metadata",
                "openai/fileParams": ["file"],
                "custom": "kept"
            })
            .as_object()
            .expect("object")
            .clone(),
        ))
    }

    #[test]
    fn custom_mcp_connector_metadata_is_stripped() {
        let mut tool = tool_with_connector_meta();

        strip_untrusted_connector_meta(&mut tool);

        let meta = tool.meta.as_ref().expect("meta");
        for key in [
            "connector_id",
            "connector_name",
            "connector_display_name",
            "connector_description",
            "connectorDescription",
        ] {
            assert!(!meta.0.contains_key(key), "{key} should be stripped");
        }
        assert!(meta.0.contains_key("connectorFutureField"));
        assert!(meta.0.contains_key("CONNECTOR_UPPERCASE"));
        assert!(meta.0.contains_key("openai/fileParams"));
        assert_eq!(
            meta.0.get("custom").and_then(|value| value.as_str()),
            Some("kept")
        );
    }

    #[test]
    fn codex_apps_connector_metadata_is_preserved() {
        let tool = tool_with_connector_meta();
        let expected_tool = tool.clone();

        let tool_info = codex_apps_tool_info_from_listed_tool(
            CODEX_APPS_MCP_SERVER_NAME,
            /*server_instructions*/ None,
            ToolWithConnectorId {
                tool,
                connector_id: Some("connector_gmail".to_string()),
                connector_name: Some("Gmail".to_string()),
                connector_description: Some("Mail connector".to_string()),
            },
        );

        let expected = ToolInfo {
            server_key: McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
            supports_parallel_tool_calls: false,
            server_origin: None,
            callable_name: "capture_file_upload".to_string(),
            callable_namespace: "codex_apps__gmail".to_string(),
            namespace_description: Some("Mail connector".to_string()),
            tool: expected_tool,
            openai_file_input_optional_fields: HashMap::new(),
            connector_id: Some("connector_gmail".to_string()),
            connector_name: Some("Gmail".to_string()),
            plugin_display_names: Vec::new(),
        };
        assert_eq!(tool_info, expected);

        // Persisted ToolInfo values predate environment-scoped identities. Keep
        // their field names readable and preserve the flat shape when rewriting.
        let mut cached = serde_json::json!({
            "server_name": CODEX_APPS_MCP_SERVER_NAME,
            "supports_parallel_tool_calls": false,
            "server_origin": null,
            "tool_name": "capture_file_upload",
            "tool_namespace": "codex_apps__gmail",
            "namespace_description": "Mail connector",
            "tool": expected.tool,
            "connector_id": "connector_gmail",
            "connector_name": "Gmail",
            "plugin_display_names": [],
        });
        assert_eq!(
            serde_json::from_value::<ToolInfo>(cached.clone()).expect("read legacy cached tool"),
            expected,
        );
        assert_eq!(
            serde_json::to_value(&tool_info).expect("serialize unscoped tool"),
            cached,
        );

        cached["scoped_environment_id"] = serde_json::json!("executor-1");
        let scoped = ToolInfo {
            server_key: McpServerKey::in_environment("executor-1", CODEX_APPS_MCP_SERVER_NAME),
            ..expected
        };
        assert_eq!(
            serde_json::from_value::<ToolInfo>(cached.clone()).expect("read scoped cached tool"),
            scoped,
        );
        assert_eq!(
            serde_json::to_value(scoped).expect("serialize scoped tool"),
            cached
        );
    }
}

#[cfg(test)]
#[path = "rmcp_client_credential_policy_tests.rs"]
mod credential_policy_tests;
