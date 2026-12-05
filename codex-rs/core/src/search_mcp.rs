//! Ordinary Search MCP admission for tool planning and execution.

use anyhow::ensure;
use codex_api::SEARCH_MCP_CONNECTOR_ID;
use codex_api::search_mcp_resource_action;
use codex_config::WebSearchModeRequirement;
use codex_features::Feature;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::MCP_TOOL_CODEX_APPS_META_KEY;
use codex_mcp::ToolInfo;
use codex_protocol::config_types::WebSearchMode;
use serde_json::Map;
use serde_json::Value;

use crate::config::Config;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(crate) fn is_registered_web_run(tool: &ToolInfo) -> bool {
    tool.server_name() == CODEX_APPS_MCP_SERVER_NAME
        && tool.connector_id.as_deref() == Some(SEARCH_MCP_CONNECTOR_ID)
        && tool.tool.name.rsplit('.').next() == Some("web_run")
}

pub(crate) fn check_web_run_policy(config: &Config) -> anyhow::Result<()> {
    let requirements = config.config_layer_stack.requirements_toml();
    ensure!(
        !requirements
            .allowed_web_search_modes
            .as_ref()
            .is_some_and(|modes| {
                modes
                    .iter()
                    .all(|mode| *mode == WebSearchModeRequirement::Disabled)
            }),
        "Web search is disabled by admin policy"
    );
    match config.use_search_mcp {
        None => {}
        Some(false) => anyhow::bail!("Client selected native web search"),
        Some(true) => {
            ensure!(
                config.web_search_mode.value() != WebSearchMode::Disabled,
                "Web search is disabled"
            );
            ensure!(
                config.features.required_value(Feature::StandaloneWebSearch) != Some(true),
                "Search settings require native web search"
            );
        }
    }
    Ok(())
}

pub(crate) fn request_resource_uri(metadata: &Map<String, Value>) -> Option<&Value> {
    metadata
        .get(MCP_TOOL_CODEX_APPS_META_KEY)?
        .get("resource_uri")
}

pub(crate) fn can_route_to_web_run(server: &str, tool: &str, resource_uri: Option<&Value>) -> bool {
    server == CODEX_APPS_MCP_SERVER_NAME
        && (resource_uri
            .and_then(Value::as_str)
            .and_then(search_mcp_resource_action)
            == Some("web_run")
            || tool.rsplit_once('.').is_some_and(|(namespace, action)| {
                action == "web_run"
                    && (namespace == "search_service"
                        || namespace.starts_with("search_service__service"))
            }))
}

pub(crate) fn registered_route_can_run_web_search(tool: &ToolInfo) -> bool {
    is_registered_web_run(tool)
        || can_route_to_web_run(
            tool.server_name(),
            &tool.tool.name,
            tool.tool.meta.as_deref().and_then(request_resource_uri),
        )
}

/// Applies the issuing agent's policy and returns whether Core must supply search metadata.
pub(crate) fn admit_model_call(turn: &TurnContext, tool: &ToolInfo) -> anyhow::Result<bool> {
    if !registered_route_can_run_web_search(tool) {
        return Ok(false);
    }
    check_web_run_policy(&turn.config)?;
    let managed = turn.config.use_search_mcp == Some(true);
    ensure!(!managed || turn.apps_enabled(), "Apps MCP is disabled");
    Ok(managed)
}

pub(crate) async fn check_raw_web_run(session: &Session) -> anyhow::Result<()> {
    let config = session.get_config().await;
    check_web_run_policy(&config)
        .and_then(|()| {
            ensure!(
                config.use_search_mcp.is_none(),
                "Search MCP requires an executing model step"
            );
            Ok(())
        })
        .inspect_err(|_| record_execution_denied(session))
}

pub(crate) fn record_execution_denied(session: &Session) {
    session.services.session_telemetry.counter(
        "codex.search_mcp.execution_denied",
        /*inc*/ 1,
        &[],
    );
}
