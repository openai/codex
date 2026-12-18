//! Optional model-catalog overrides for harness-owned incremental tool notices.

use codex_utils_cached_str::CodexCachedStr;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Incremental tool notice overrides; missing/null or >512-byte values use bundled defaults.
/// An empty deferral header suppresses its list. Blank direct namespace headers use bundled
/// defaults. Other empty strings omit only static text.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct IncrementalToolMessages {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_update_hint: Option<CodexCachedStr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_tools_header: Option<CodexCachedStr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_namespaces_header: Option<CodexCachedStr>,
    /// Nonblank header for direct namespaces that return using retained definitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_direct_tool_namespaces_header: Option<CodexCachedStr>,
    /// Nonblank header for withdrawn direct namespaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_direct_tool_namespaces_header: Option<CodexCachedStr>,
    /// Literal header for newly deferred tools available in ALL_TOOLS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_tools_exec_header: Option<CodexCachedStr>,
    /// Literal header for newly deferred tools available only through native tool search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_tools_search_header: Option<CodexCachedStr>,
    /// Prefix supporting `{name}`; the namespace instructions are appended verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_instructions_prefix: Option<CodexCachedStr>,
    /// Message supporting `{name}` when a namespace's instructions are cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_instructions_cleared: Option<CodexCachedStr>,
    /// Literal hint before changed Code Mode tool definitions and namespace instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_tools_update_hint: Option<CodexCachedStr>,
    /// Literal header before removed Code Mode tool and namespace-instruction identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_tools_removed_definitions_header: Option<CodexCachedStr>,
}
