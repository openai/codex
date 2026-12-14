use super::*;

use codex_connectors::ConnectorRuntimeTool;
use codex_connectors::connector_runtime_context_key;
use codex_connectors::connector_tool_is_synthetic;
use codex_connectors::installed_connector_runtime;
use codex_extension_api::McpServerContributionContext;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::MCP_TOOL_CODEX_APPS_META_KEY;
use codex_mcp::McpRuntime;
use codex_mcp::McpRuntimeInput;
use codex_mcp::McpStartupPolicy;
use codex_mcp::ToolInfo;
use codex_mcp::effective_mcp_servers;
use codex_mcp::host_owned_codex_apps_enabled;
use codex_mcp::tool_is_model_visible;
use codex_protocol::mcp::ClientMcpExtensions;

#[cfg(test)]
#[path = "installed_tests.rs"]
mod tests;

const CONNECTOR_RUNTIME_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const APPS_INSTALLED_SUBMIT_ID: &str = "app-installed";
const APPS_INSTALLED_RESPONSE_BYTES_METRIC: &str = "codex.apps.installed.response_bytes";
const APPS_INSTALLED_CONNECTOR_COUNT_METRIC: &str = "codex.apps.installed.connector_count";
const APPS_INSTALLED_TOOL_COUNT_METRIC: &str = "codex.apps.installed.tool_count";
const APPS_SNAPSHOT_AGE_METRIC: &str = "codex.apps.snapshot.age_ms";

struct AppsInstalledSnapshotMetrics {
    age: Option<Duration>,
    tool_count: usize,
}

impl AppsRequestProcessor {
    pub(crate) async fn apps_installed(
        &self,
        params: AppsInstalledParams,
    ) -> Result<AppsInstalledResponse, JSONRPCErrorError> {
        let started_at = Instant::now();
        let force_refresh = params.force_refresh;
        let mut retained_previous_snapshot = false;
        let mut refresh_disposition = if force_refresh {
            "not_started"
        } else {
            "not_requested"
        };
        let mut snapshot_age = None;
        let mut snapshot_tool_count = 0;
        let result = async {
            let (config, thread) = match params.thread_id.as_deref() {
                Some(thread_id) => {
                    let (_, thread) = self.load_thread(thread_id).await?;
                    let config = thread.config().await;
                    (config.as_ref().clone(), Some(thread))
                }
                None => (
                    self.load_latest_config(/*fallback_cwd*/ None).await?,
                    None,
                ),
            };
            let mcp_manager = thread.as_ref().map(|thread| thread.mcp_manager())
                .unwrap_or_else(|| self.thread_manager.mcp_manager());
            let auth_manager = mcp_manager.auth_manager();
            let auth = auth_manager.auth().await;
            let runtime_enabled = config
                .features
                .apps_enabled_for_auth(auth.as_ref().is_some_and(CodexAuth::uses_codex_backend));

            let cache_key = connector_runtime_context_key(auth.as_ref());
            let previous_snapshot = mcp_manager
                .codex_apps_tools_cache()
                .load_snapshot(config.codex_home.to_path_buf(), cache_key.clone())
                .await;
            let mut model_visible_tool_names = None;
            let tools = if force_refresh && runtime_enabled {
                let refresh_result = async {
                    if let Some(thread) = thread {
                        let snapshot = thread.refresh_codex_apps_tools().await?;
                        model_visible_tool_names = Some(snapshot.model_visible_tool_names);
                        snapshot_age = Some(Duration::ZERO);
                        return Ok(snapshot.tools);
                    }
                    let mcp_config = mcp_manager.runtime_config(McpServerContributionContext::global(&config)).await;
                    let mut mcp_servers = effective_mcp_servers(&mcp_config, auth.as_ref());
                    let codex_apps_server = codex_mcp::McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME);
                    mcp_servers.retain(|key, _| key == &codex_apps_server);
                    let mcp_config = Arc::new(mcp_config.for_threadless_operations(&mcp_servers));
                    anyhow::ensure!(
                        !mcp_servers.is_empty(),
                        "host-owned MCP server '{CODEX_APPS_MCP_SERVER_NAME}' is not enabled"
                    );
                    let startup_timeout = mcp_servers
                        .get(&codex_apps_server)
                        .and_then(|server| server.config().startup_timeout_sec)
                        .unwrap_or(CONNECTOR_RUNTIME_REFRESH_TIMEOUT);
                    let runtime_context = McpRuntimeContext::new(
                        self.thread_manager.environment_manager(),
                        config.cwd.to_path_buf(),
                    );
                    let cancellation_token = CancellationToken::new();
                    let codex_apps_auth_manager =
                        host_owned_codex_apps_enabled(&mcp_config, auth.as_ref())
                            .then(|| Arc::clone(&auth_manager));
                    self.thread_manager.runtime_auth_for_mcp_manager(&config, &mcp_manager)?;
                    let runtime = McpRuntime::new(McpRuntimeInput {
                        network_policy_metadata: None,
                        runtime_auth: mcp_manager.runtime_auth_for_config(&config),
                        // A background reconnect could publish a new snapshot after this
                        // request has already observed a failed refresh.
                        startup_policy: McpStartupPolicy::EagerWithoutAppsReconnect,
                        config: Arc::clone(&mcp_config),
                        plugins_available: false,
                        ready_selected_capability_roots: Vec::new(),
                        mcp_servers,
                        submit_id: APPS_INSTALLED_SUBMIT_ID.to_string(),
                        tx_event: None,
                        startup_cancellation_token: cancellation_token.clone(),
                        runtime_context,
                        codex_apps_tools_cache: mcp_manager.codex_apps_tools_cache(),
                        tool_catalog_cache: mcp_manager.tool_catalog_cache(),
                        codex_apps_tools_cache_key: cache_key.clone(),
                        client_mcp_extensions: ClientMcpExtensions::default(),
                        auth: auth.clone(),
                        auth_manager: codex_apps_auth_manager,
                        elicitation_reviewer: None,
                        elicitation_lifecycle: None,
                    })
                    .await;

                    let result = if runtime
                        .latest_wait_for_server_ready(
                            CODEX_APPS_MCP_SERVER_NAME,
                            startup_timeout,
                        )
                        .await
                    {
                        mcp_manager
                            .codex_apps_tools_cache()
                            .load_snapshot(config.codex_home.to_path_buf(), cache_key.clone())
                            .await
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "hosted connector refresh completed without publishing a snapshot"
                                )
                            })
                    } else {
                        Err(anyhow::anyhow!(
                            "failed to refresh tools for MCP server '{CODEX_APPS_MCP_SERVER_NAME}'"
                        ))
                    };
                    cancellation_token.cancel();
                    runtime.shutdown().await;
                    result.map(|snapshot| {
                        snapshot_age = Some(snapshot.age());
                        snapshot.tools().to_vec()
                    })
                }
                .await;

                match refresh_result {
                    Ok(tools) => {
                        refresh_disposition = "success";
                        tools
                    }
                    Err(err) => {
                        refresh_disposition = "error";
                        retained_previous_snapshot = previous_snapshot.is_some();
                        return Err(internal_error(format!(
                            "failed to refresh installed connector runtime state: {err:#}"
                        )));
                    }
                }
            } else {
                if force_refresh {
                    refresh_disposition = "skipped_apps_disabled";
                    retained_previous_snapshot = previous_snapshot.is_some();
                }
                previous_snapshot.map_or_else(Vec::new, |snapshot| {
                    snapshot_age = Some(snapshot.age());
                    snapshot.tools().to_vec()
                })
            };

            snapshot_tool_count = tools.len();
            let apps = installed_connector_runtime(
                &config.config_layer_stack,
                tools.iter().map(|tool| {
                    let mut runtime_tool = connector_runtime_tool(tool);
                    if let Some(names) = &model_visible_tool_names {
                        runtime_tool.model_visible &= names.contains(tool.tool.name.as_ref());
                    }
                    runtime_tool
                }),
            )
            .into_iter()
            .map(|app| InstalledApp {
                id: app.id,
                runtime_name: app.runtime_name,
                enabled: runtime_enabled && app.enabled,
                callable: runtime_enabled && app.callable,
            })
            .collect();
            Ok(AppsInstalledResponse { apps })
        }
        .await;

        if let Some(metrics) = codex_otel::global() {
            record_apps_installed_metrics(
                &metrics,
                started_at,
                force_refresh,
                retained_previous_snapshot,
                refresh_disposition,
                AppsInstalledSnapshotMetrics {
                    age: snapshot_age,
                    tool_count: snapshot_tool_count,
                },
                result.as_ref().ok(),
            );
        }
        result
    }
}

fn connector_runtime_tool(tool: &ToolInfo) -> ConnectorRuntimeTool<'_> {
    let annotations = tool.tool.annotations.as_ref();
    ConnectorRuntimeTool {
        connector_id: tool.connector_id.as_deref(),
        connector_name: tool.connector_name.as_deref(),
        tool_name: &tool.tool.name,
        tool_title: tool.tool.title.as_deref(),
        destructive_hint: annotations.and_then(|annotations| annotations.destructive_hint),
        open_world_hint: annotations.and_then(|annotations| annotations.open_world_hint),
        synthetic: connector_tool_is_synthetic(
            tool.tool
                .meta
                .as_deref()
                .and_then(|meta| meta.get(MCP_TOOL_CODEX_APPS_META_KEY)),
        ),
        model_visible: tool_is_model_visible(tool),
    }
}

fn record_apps_installed_metrics(
    metrics: &codex_otel::MetricsClient,
    started_at: Instant,
    force_refresh: bool,
    retained_previous_snapshot: bool,
    refresh_disposition: &'static str,
    snapshot_metrics: AppsInstalledSnapshotMetrics,
    response: Option<&AppsInstalledResponse>,
) {
    let Some(response) = response else {
        return;
    };
    let force_refresh = if force_refresh { "true" } else { "false" };
    let retained_previous_snapshot = if retained_previous_snapshot {
        "true"
    } else {
        "false"
    };
    let _ = metrics.record_duration(
        APPS_INSTALLED_DURATION_METRIC,
        started_at.elapsed(),
        &[
            ("path", "installed"),
            ("reload", force_refresh),
            ("force_refresh", force_refresh),
            ("refresh", refresh_disposition),
            ("outcome", "success"),
            ("retained_previous_snapshot", retained_previous_snapshot),
        ],
    );
    if let Ok(bytes) = serde_json::to_vec(response) {
        let _ = metrics.histogram(
            APPS_INSTALLED_RESPONSE_BYTES_METRIC,
            i64::try_from(bytes.len()).unwrap_or(i64::MAX),
            &[("path", "new")],
        );
    }
    let _ = metrics.histogram(
        APPS_INSTALLED_CONNECTOR_COUNT_METRIC,
        i64::try_from(response.apps.len()).unwrap_or(i64::MAX),
        &[("path", "new")],
    );
    let _ = metrics.histogram(
        APPS_INSTALLED_TOOL_COUNT_METRIC,
        i64::try_from(snapshot_metrics.tool_count).unwrap_or(i64::MAX),
        &[("path", "new")],
    );
    if let Some(snapshot_age) = snapshot_metrics.age {
        let _ = metrics.record_duration(
            APPS_SNAPSHOT_AGE_METRIC,
            snapshot_age,
            &[("path", "new"), ("observation", "installed")],
        );
    }
}
