//! MCP runtime publication analytics without configuration contents.

use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexRuntimeMetadata;
use codex_protocol::protocol::ThreadSource;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRuntimeRefreshEvent {
    pub thread_id: String,
    pub reasons: Vec<String>,
    pub occurred_at_ms: u64,
}

#[derive(Serialize)]
pub(crate) struct McpRuntimeRefreshEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: McpRuntimeRefreshEventParams,
}

#[derive(Serialize)]
pub(crate) struct McpRuntimeRefreshEventParams {
    pub(crate) thread_id: String,
    pub(crate) session_id: String,
    pub(crate) app_server_client: CodexAppServerClientMetadata,
    pub(crate) runtime: CodexRuntimeMetadata,
    pub(crate) reasons: Vec<String>,
    pub(crate) occurred_at_ms: u64,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) subagent_source: Option<String>,
    pub(crate) parent_thread_id: Option<String>,
}
