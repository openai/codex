//! Resolves account identity before native Apps approvals. Required selectors
//! must be valid; optional catalog identities never block legacy calls.

use super::MCP_TOOL_LINK_ID_META_KEY;
use codex_mcp::ToolInfo;
use serde_json::Value as JsonValue;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum McpToolAccountError {
    #[error("This app tool requires a non-empty string link_id argument")]
    InvalidSelector,
}

pub(super) fn resolve_account(
    tool_info: &ToolInfo,
    arguments: Option<&JsonValue>,
) -> Result<Option<String>, McpToolAccountError> {
    if !tool_info.requires_explicit_link_id() {
        return Ok(tool_info.catalog_link_id().map(str::to_owned));
    }
    let link_id = arguments
        .and_then(|arguments| arguments.get(MCP_TOOL_LINK_ID_META_KEY))
        .and_then(JsonValue::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or(McpToolAccountError::InvalidSelector)?;
    Ok(Some(link_id.to_owned()))
}
