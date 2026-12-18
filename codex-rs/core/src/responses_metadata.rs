use codex_protocol::RequestCountry;
use std::collections::BTreeMap;
use std::collections::HashMap;

use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionStrategy;
use codex_analytics::CompactionTrigger;
use codex_git_utils::SanitizedGitUrl;
use codex_protocol::ContextWindowId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_utils_string::to_ascii_json_string;
use http::HeaderMap as ApiHeaderMap;
use http::HeaderValue;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::watch;

use crate::client::X_CODEX_INSTALLATION_ID_HEADER;
use crate::client::X_CODEX_PARENT_THREAD_ID_HEADER;
use crate::client::X_CODEX_TURN_METADATA_HEADER;
use crate::client::X_CODEX_WINDOW_ID_HEADER;
use crate::client::X_OPENAI_SUBAGENT_HEADER;
use codex_history::HistoryInitialization;

pub(crate) const INSTALLATION_ID_KEY: &str = "installation_id";
pub(crate) const ORIGINATOR_KEY: &str = "originator";
pub(crate) const SESSION_ID_KEY: &str = "session_id";
pub(crate) const THREAD_ID_KEY: &str = "thread_id";
pub(crate) const AGENT_NAME_KEY: &str = "agent_name";
pub(crate) const TURN_ID_KEY: &str = "turn_id";
pub(crate) const WINDOW_ID_KEY: &str = "window_id";
pub(crate) const WINDOW_NUMBER_KEY: &str = "window_number";
pub(crate) const CONTEXT_WINDOW_ID_KEY: &str = "context_window_id";
pub(crate) const REQUEST_KIND_KEY: &str = "request_kind";
pub(crate) const COMPACTION_KEY: &str = "compaction";
// Keep the removed inventory reserved so callers cannot reintroduce oversized metadata.
pub(crate) const LEGACY_CODE_MODE_TOOL_NAMES_KEY: &str = "code_mode_tool_names";
pub(crate) const TOOL_NAMESPACES_INFO_KEY: &str = "tool_namespaces_info";
pub(crate) const TURN_STARTED_AT_UNIX_MS_KEY: &str = "turn_started_at_unix_ms";
pub(crate) const HISTORY_INGEST_REQUESTED_KEY: &str = "history_ingest_requested";
pub(crate) const ANALYTICS_ENABLED_KEY: &str = "analytics_enabled";
pub(crate) const HISTORY_INITIALIZATION_KEY: &str = "history_initialization";
// ResponsesAPI rejects a whole client_metadata value above this character limit.
// Turn metadata is ASCII JSON, so its byte and character lengths are identical.
const MAX_TURN_METADATA_BYTES: usize = 8096;
const SAMPLING_REQUEST_ID_KEY: &str = "sampling_request_id";
const PREDECESSOR_RESPONSE_IDS_KEY: &str = "predecessor_response_ids";

pub(crate) const FORKED_FROM_THREAD_ID_KEY: &str = "forked_from_thread_id";
pub(crate) const FORKED_FROM_ORDINAL_EXCLUSIVE_KEY: &str = "forked_from_ordinal_exclusive";
pub(crate) const PARENT_THREAD_ID_KEY: &str = "parent_thread_id";
pub(crate) const PARENT_TURN_ID_KEY: &str = "parent_turn_id";
pub(crate) const ROOT_TURN_ID_KEY: &str = "root_turn_id";
pub(crate) const SUBAGENT_KIND_KEY: &str = "subagent_kind";
pub(crate) const THREAD_SOURCE_KEY: &str = "thread_source";
pub(crate) const TURN_TRIGGER_KEY: &str = "turn_trigger";
pub(crate) const SANDBOX_KEY: &str = "sandbox";
pub(crate) const SANDBOX_MODE_KEY: &str = "sandbox_mode";
pub(crate) const AUTO_REVIEW_ENABLED_KEY: &str = "auto_review_enabled";
pub(crate) const NODE_REPL_AUTO_REVIEW_REQUIRED_KEY: &str = "node_repl_auto_review_required";
pub(crate) const NODE_REPL_DISABLED_KEY: &str = "node_repl_disabled";
pub(crate) const WORKSPACES_KEY: &str = "workspaces";

pub(crate) const CLIENT_SESSION_VIRTUAL_HEADER: &str = "ws_request_header_oai_client_session";

// App-server clients can specify additional metadata in the `responsesapi_client_metadata` param
// when submitting a turn, but they must not override fields owned by core.
const RESERVED_METADATA_KEYS: &[&str] = &[
    crate::session::cyber_fallback::RETRY_MARKER,
    CLIENT_SESSION_VIRTUAL_HEADER,
    "guardian_credits_requested",
    "guardian_recorded_items",
    INSTALLATION_ID_KEY,
    X_CODEX_INSTALLATION_ID_HEADER,
    SESSION_ID_KEY,
    THREAD_ID_KEY,
    AGENT_NAME_KEY,
    TURN_ID_KEY,
    WINDOW_ID_KEY,
    WINDOW_NUMBER_KEY,
    CONTEXT_WINDOW_ID_KEY,
    X_CODEX_WINDOW_ID_HEADER,
    X_CODEX_TURN_METADATA_HEADER,
    X_CODEX_PARENT_THREAD_ID_HEADER,
    X_OPENAI_SUBAGENT_HEADER,
    REQUEST_KIND_KEY,
    COMPACTION_KEY,
    LEGACY_CODE_MODE_TOOL_NAMES_KEY,
    TOOL_NAMESPACES_INFO_KEY,
    TURN_STARTED_AT_UNIX_MS_KEY,
    HISTORY_INGEST_REQUESTED_KEY,
    ANALYTICS_ENABLED_KEY,
    HISTORY_INITIALIZATION_KEY,
    FORKED_FROM_THREAD_ID_KEY,
    FORKED_FROM_ORDINAL_EXCLUSIVE_KEY,
    PARENT_THREAD_ID_KEY,
    PARENT_TURN_ID_KEY,
    ROOT_TURN_ID_KEY,
    SAMPLING_REQUEST_ID_KEY,
    PREDECESSOR_RESPONSE_IDS_KEY,
    SUBAGENT_KIND_KEY,
    THREAD_SOURCE_KEY,
    TURN_TRIGGER_KEY,
    SANDBOX_KEY,
    SANDBOX_MODE_KEY,
    AUTO_REVIEW_ENABLED_KEY,
    NODE_REPL_AUTO_REVIEW_REQUIRED_KEY,
    NODE_REPL_DISABLED_KEY,
    WORKSPACES_KEY,
];

// These keys were previously valid user configuration. Accept existing configs while filtering
// their values before constructing Core-owned request metadata.
const BACKWARD_COMPATIBLE_RESERVED_METADATA_KEYS: &[&str] = &[
    SAMPLING_REQUEST_ID_KEY,
    PREDECESSOR_RESPONSE_IDS_KEY,
    CLIENT_SESSION_VIRTUAL_HEADER,
    "guardian_recorded_items",
    WINDOW_NUMBER_KEY,
    FORKED_FROM_ORDINAL_EXCLUSIVE_KEY,
    ANALYTICS_ENABLED_KEY,
];
const MAX_EXTRA_METADATA_ENTRIES: usize = 16;
const MAX_EXTRA_METADATA_KEY_BYTES: usize = 64;
pub(crate) const MAX_EXTRA_METADATA_VALUE_BYTES: usize = 128;

/// Metadata attached to model requests whose purpose is conversation compaction.
///
/// This covers both local and remote compaction requests sent through the `/responses` path. These
/// fields describe the operation at dispatch time. Post-response outcomes such as status, error,
/// duration, and token deltas remain in compaction analytics events.
#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct CompactionTurnMetadata {
    trigger: CompactionTrigger,
    reason: CompactionReason,
    implementation: CompactionImplementation,
    phase: CompactionPhase,
    strategy: CompactionStrategy,
}

impl CompactionTurnMetadata {
    pub(crate) fn new(
        trigger: CompactionTrigger,
        reason: CompactionReason,
        implementation: CompactionImplementation,
        phase: CompactionPhase,
    ) -> Self {
        Self {
            trigger,
            reason,
            implementation,
            phase,
            strategy: CompactionStrategy::Memento,
        }
    }

    pub(crate) fn trigger(self) -> CompactionTrigger {
        self.trigger
    }

    pub(crate) fn reason(self) -> CompactionReason {
        self.reason
    }

    pub(crate) fn implementation(self) -> CompactionImplementation {
        self.implementation
    }

    pub(crate) fn phase(self) -> CompactionPhase {
        self.phase
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CodexResponsesRequestKind {
    Turn,
    Prewarm,
    Compaction(CompactionTurnMetadata),
    Memory,
}

impl CodexResponsesRequestKind {
    fn metadata(self) -> (&'static str, Option<CompactionTurnMetadata>) {
        match self {
            CodexResponsesRequestKind::Turn => ("turn", None),
            CodexResponsesRequestKind::Prewarm => ("prewarm", None),
            CodexResponsesRequestKind::Compaction(metadata) => ("compaction", Some(metadata)),
            CodexResponsesRequestKind::Memory => ("memory", None),
        }
    }

    fn has_thread_identity(self) -> bool {
        !matches!(self, CodexResponsesRequestKind::Memory)
    }
}

#[derive(Clone, Debug, Serialize, Default)]
pub(crate) struct TurnMetadataWorkspace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) associated_remote_urls: Option<BTreeMap<String, SanitizedGitUrl>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) latest_git_commit_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) has_changes: Option<bool>,
}

/// Model-visible namespaces indexed by their effective Responses Lite names.
pub(crate) type TurnToolNamespacesInfo = BTreeMap<String, TurnToolNamespaceInfo>;

/// The model-visible functions belonging to one effective namespace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TurnToolNamespaceInfo {
    pub(crate) name: String,
    pub(crate) functions: BTreeMap<String, TurnToolFunctionInfo>,
}

/// The effective per-turn exposure of one model-visible function.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TurnToolFunctionInfo {
    pub(crate) name: String,
    pub(crate) direct: bool,
    pub(crate) code_mode_name: Option<String>,
    pub(crate) deferred: bool,
    pub(crate) source: TurnToolSource,
}

/// The owner responsible for dispatching one effective tool function.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TurnToolSource {
    Harness,
    Mcp { server_name: String },
}

/// Caller-owned snapshot of Codex metadata sent to ResponsesAPI.
///
/// The full Codex turn metadata blob is transported canonically as
/// `client_metadata["x-codex-turn-metadata"]`. Flat `client_metadata` keys and direct HTTP/ws
/// headers are generated compatibility projections of this snapshot, not separate sources of
/// truth.
#[derive(Clone, Debug)]
pub struct CodexResponsesMetadata {
    /// Trusted country captured for this request.
    pub(crate) request_country: RequestCountry,
    /// The private reviewer forwards recorded items through its parent's raw-event subscription.
    pub(crate) guardian_recorded_items: bool,
    /// Guardian parent reference; projected only onto a Guardian request.
    pub(crate) parent_response_id: Option<String>,
    /// Deferred schema for encrypted evidence in a Guardian turn. Never sent as metadata.
    pub(crate) guardian_replay_tool: Option<std::sync::Arc<codex_tools::ResponsesApiNamespace>>,
    /// Same logical sampling step across retries. Only sent in the internal create body.
    pub(crate) sampling_request_id: Option<uuid::Uuid>,
    /// Sources of this attempt's prompt, including pending agent messages.
    pub(crate) predecessor_response_ids: Option<Vec<String>>,
    /// Transport-only parent pin; never projected into headers or body metadata.
    pub(crate) parent_routing_affinity: Option<codex_http_client::ChatGptRoutingAffinity>,
    pub(crate) installation_id: String,
    pub(crate) session_id: String,
    pub(crate) thread_id: String,
    pub(crate) agent_name: Option<String>,
    pub(crate) turn_id: Option<String>,
    pub(crate) routing_hint: Option<HeaderValue>,
    pub(crate) window_id: String,
    pub(crate) window_number: Option<u64>,
    pub(crate) context_window_id: Option<ContextWindowId>,
    pub(crate) history_initialization: Option<HistoryInitialization>,
    pub(crate) request_kind: Option<CodexResponsesRequestKind>,
    pub(crate) forked_from_thread_id: Option<ThreadId>,
    pub(crate) forked_from_ordinal_exclusive: Option<u64>,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) parent_turn_id: Option<String>,
    pub(crate) root_turn_id: Option<String>,
    pub(crate) subagent_header: Option<String>,
    pub(crate) subagent_kind: Option<String>,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) turn_trigger: Option<String>,
    pub(crate) sandbox: Option<String>,
    pub(crate) sandbox_mode: Option<String>,
    pub(crate) auto_review_enabled: Option<bool>,
    pub(crate) node_repl_auto_review_required: Option<bool>,
    pub(crate) node_repl_disabled: Option<bool>,
    pub(crate) workspaces: BTreeMap<String, TurnMetadataWorkspace>,
    /// Same-turn updates for refreshing the WebSocket frame after connection setup.
    /// The receiver does not own the Git task and is never serialized.
    pub(crate) workspace_updates: Option<watch::Receiver<BTreeMap<String, TurnMetadataWorkspace>>>,
    pub(crate) pre_connect_workspaces: Option<Workspaces>,
    pub(crate) tool_namespaces_info: Option<TurnToolNamespacesInfo>,
    pub(crate) turn_started_at_unix_ms: Option<i64>,
    pub(crate) history_ingest_requested: Option<bool>,
    /// Selected session analytics client's collection state, independent of event eligibility or delivery.
    /// Absent when the request has no initialized session analytics context.
    pub(crate) analytics_enabled: Option<bool>,
    /// Original session attribution from the turn submitter, sent only on eligible WebSocket turns.
    pub(crate) client_session: Option<String>,
    pub(crate) extra: BTreeMap<String, String>,
}

impl CodexResponsesMetadata {
    /// Adds a Git-confirmed positive observation to an otherwise unknown Memory status.
    /// A completed full scan wins, and an independently observed HEAD must match.
    pub fn apply_memory_git_change_observation(
        &mut self,
        repo_root: &std::path::Path,
        observed: codex_git_utils::GitWorktreeStatus,
    ) {
        if !matches!(self.request_kind, Some(CodexResponsesRequestKind::Memory))
            || !observed.has_changes
        {
            return;
        }
        let Some(workspace) = self
            .workspaces
            .get_mut(repo_root.to_string_lossy().as_ref())
        else {
            return;
        };
        if workspace.has_changes.is_none()
            && let Some(head) = observed.head_commit_hash
            && workspace.latest_git_commit_hash.as_deref() == Some(head.0.as_str())
        {
            workspace.has_changes = Some(true);
        }
    }
    pub(crate) fn new(
        installation_id: String,
        session_id: String,
        thread_id: String,
        window_id: String,
    ) -> Self {
        Self {
            request_country: RequestCountry::default(),
            parent_response_id: None,
            sampling_request_id: None,
            predecessor_response_ids: None,
            parent_routing_affinity: None,
            guardian_replay_tool: None,
            guardian_recorded_items: false,
            installation_id,
            session_id,
            thread_id,
            agent_name: None,
            turn_id: None,
            routing_hint: None,
            window_id,
            window_number: None,
            context_window_id: None,
            history_initialization: None,
            request_kind: None,
            forked_from_thread_id: None,
            forked_from_ordinal_exclusive: None,
            parent_thread_id: None,
            parent_turn_id: None,
            root_turn_id: None,
            subagent_header: None,
            subagent_kind: None,
            thread_source: None,
            turn_trigger: None,
            sandbox: None,
            sandbox_mode: None,
            auto_review_enabled: None,
            node_repl_auto_review_required: None,
            node_repl_disabled: None,
            workspaces: BTreeMap::new(),
            workspace_updates: None,
            pre_connect_workspaces: None,
            tool_namespaces_info: None,
            turn_started_at_unix_ms: None,
            history_ingest_requested: None,
            analytics_enabled: None,
            client_session: None,
            extra: BTreeMap::new(),
        }
    }

    pub(crate) fn has_turn_metadata(&self) -> bool {
        self.request_kind.is_some()
    }

    pub(crate) fn refresh_websocket_workspaces(&mut self) {
        if let Some(updates) = &self.workspace_updates {
            let latest = updates.borrow();
            if latest.has_changed() {
                self.pre_connect_workspaces =
                    Some(std::mem::replace(&mut self.workspaces, latest.clone()));
            }
        }
    }

    fn frame_or_original_json(
        &self,
        payload: CodexTurnMetadataPayload<'_>,
    ) -> serde_json::Result<String> {
        let (json, fitted) = bounded_turn_metadata_json(&payload)?;
        let Some(previous) = &self.pre_connect_workspaces else {
            return Ok(json);
        };
        if fitted.is_none() && json.len() <= MAX_TURN_METADATA_BYTES {
            return Ok(json);
        }

        // Only on overflow, compare what both snapshots can send with the same
        // frame fields. A URL that never fit shouldn't block a late Git update.
        let (original, old_fitted) = bounded_turn_metadata_json(&CodexTurnMetadataPayload {
            workspaces: non_empty_workspaces(previous),
            ..payload
        })?;
        if original.len() <= MAX_TURN_METADATA_BYTES && json.len() > MAX_TURN_METADATA_BYTES {
            return Ok(original);
        }
        if let Some(fitted) = fitted {
            for (path, workspace) in old_fitted.as_ref().unwrap_or(previous) {
                let kept = fitted
                    .get(path)
                    .and_then(|ws| ws.associated_remote_urls.as_ref());
                for (name, url) in workspace.associated_remote_urls.iter().flatten() {
                    if kept.and_then(|urls| urls.get(name)) != Some(url) {
                        return Ok(original);
                    }
                }
            }
        }
        Ok(json)
    }

    pub(crate) fn turn_metadata_json(&self) -> Option<String> {
        self.frame_or_original_json(self.turn_metadata_payload())
            .ok()
    }

    fn provider_turn_metadata_json(&self, include_internal: bool) -> Option<String> {
        if include_internal {
            return self
                .frame_or_original_json(CodexTurnMetadataPayload {
                    sampling_request_id: self.sampling_request_id,
                    predecessor_response_ids: self.predecessor_response_ids.as_deref(),
                    ..self.turn_metadata_payload()
                })
                .ok();
        }
        self.turn_metadata_json()
    }

    pub(crate) fn turn_metadata_value(&self) -> Option<Value> {
        serde_json::to_value(self.turn_metadata_payload()).ok()
    }

    pub(crate) fn client_metadata(
        &self,
        originator: &str,
        include_internal: bool,
    ) -> HashMap<String, String> {
        let mut client_metadata = HashMap::from([
            (
                X_CODEX_INSTALLATION_ID_HEADER.to_string(),
                self.installation_id.clone(),
            ),
            (ORIGINATOR_KEY.to_string(), originator.to_string()),
            (SESSION_ID_KEY.to_string(), self.session_id.clone()),
            (THREAD_ID_KEY.to_string(), self.thread_id.clone()),
            (X_CODEX_WINDOW_ID_HEADER.to_string(), self.window_id.clone()),
        ]);
        if let Some(turn_id) = &self.turn_id {
            client_metadata.insert(TURN_ID_KEY.to_string(), turn_id.clone());
        }
        if let Some(subagent_header) = &self.subagent_header {
            client_metadata.insert(
                X_OPENAI_SUBAGENT_HEADER.to_string(),
                subagent_header.clone(),
            );
        }
        if let Some(parent_thread_id) = self.parent_thread_id {
            client_metadata.insert(
                X_CODEX_PARENT_THREAD_ID_HEADER.to_string(),
                parent_thread_id.to_string(),
            );
        }
        if let Some(parent_turn_id) = &self.parent_turn_id {
            client_metadata.insert(PARENT_TURN_ID_KEY.to_string(), parent_turn_id.clone());
        }
        if let Some(root_turn_id) = &self.root_turn_id {
            client_metadata.insert(ROOT_TURN_ID_KEY.to_string(), root_turn_id.clone());
        }
        if self.has_turn_metadata()
            && let Some(turn_metadata_json) = self.provider_turn_metadata_json(include_internal)
        {
            client_metadata.insert(X_CODEX_TURN_METADATA_HEADER.to_string(), turn_metadata_json);
        }
        client_metadata
    }

    pub(crate) fn compatibility_headers(&self) -> ApiHeaderMap {
        let mut headers = ApiHeaderMap::new();
        insert_header(&mut headers, X_CODEX_WINDOW_ID_HEADER, &self.window_id);
        // Direct x-codex-turn-metadata is compatibility output. Keep the unbounded tool inventory
        // in client_metadata only so HTTP and WebSocket compatibility headers remain bounded.
        if self.has_turn_metadata()
            && let Ok((turn_metadata_json, _)) =
                bounded_turn_metadata_json(&CodexTurnMetadataPayload {
                    tool_namespaces_info: None,
                    ..self.turn_metadata_payload()
                })
        {
            insert_header(
                &mut headers,
                X_CODEX_TURN_METADATA_HEADER,
                &turn_metadata_json,
            );
        }
        if let Some(parent_thread_id) = self.parent_thread_id {
            insert_header(
                &mut headers,
                X_CODEX_PARENT_THREAD_ID_HEADER,
                &parent_thread_id.to_string(),
            );
        }
        if let Some(subagent_header) = &self.subagent_header {
            insert_header(&mut headers, X_OPENAI_SUBAGENT_HEADER, subagent_header);
        }
        headers
    }

    fn turn_metadata_payload(&self) -> CodexTurnMetadataPayload<'_> {
        let request_kind = self.request_kind;
        let (request_kind_value, compaction) = request_kind.map_or((None, None), |request_kind| {
            let (request_kind, compaction) = request_kind.metadata();
            (Some(request_kind), compaction)
        });
        let has_thread_identity =
            request_kind.is_none_or(CodexResponsesRequestKind::has_thread_identity);
        let has_request_identity =
            request_kind.is_some_and(CodexResponsesRequestKind::has_thread_identity);
        CodexTurnMetadataPayload {
            guardian_recorded_items: self.guardian_recorded_items.then_some(true),
            installation_id: has_request_identity.then_some(self.installation_id.as_str()),
            session_id: has_thread_identity.then_some(self.session_id.as_str()),
            thread_id: has_thread_identity.then_some(self.thread_id.as_str()),
            agent_name: has_thread_identity
                .then_some(self.agent_name.as_deref())
                .flatten(),
            turn_id: self.turn_id.as_deref(),
            window_id: has_request_identity.then_some(self.window_id.as_str()),
            window_number: has_request_identity.then_some(self.window_number).flatten(),
            context_window_id: self
                .context_window_id
                .as_ref()
                .filter(|_| has_request_identity)
                .map(ToString::to_string),
            request_kind: request_kind_value,
            history_initialization: self.history_initialization,
            forked_from_thread_id: self.forked_from_thread_id,
            forked_from_ordinal_exclusive: self.forked_from_ordinal_exclusive,
            parent_thread_id: self.parent_thread_id,
            parent_turn_id: self.parent_turn_id.as_deref(),
            root_turn_id: self.root_turn_id.as_deref(),
            sampling_request_id: None,
            predecessor_response_ids: None,
            subagent_kind: self.subagent_kind.as_deref(),
            thread_source: self.thread_source.as_ref(),
            turn_trigger: self.turn_trigger.as_deref(),
            sandbox: self.sandbox.as_deref(),
            sandbox_mode: self.sandbox_mode.as_deref(),
            auto_review_enabled: self.auto_review_enabled,
            node_repl_auto_review_required: self.node_repl_auto_review_required,
            node_repl_disabled: self.node_repl_disabled,
            workspaces: non_empty_workspaces(&self.workspaces),
            tool_namespaces_info: self.tool_namespaces_info.as_ref(),
            turn_started_at_unix_ms: self.turn_started_at_unix_ms,
            history_ingest_requested: self.history_ingest_requested,
            analytics_enabled: self.analytics_enabled,
            compaction,
            // Extra metadata enriches the Codex turn metadata blob, not literal top-level
            // Responses client_metadata. Product metadata is validated while loading config;
            // app-server metadata has reserved Codex-owned keys filtered when it enters turn state.
            extra: &self.extra,
        }
    }
}

pub(crate) fn subagent_header_value(session_source: &SessionSource) -> Option<String> {
    match session_source {
        SessionSource::SubAgent(subagent_source) => match subagent_source {
            SubAgentSource::Review => Some("review".to_string()),
            SubAgentSource::Compact => Some("compact".to_string()),
            SubAgentSource::MemoryConsolidation => Some("memory_consolidation".to_string()),
            SubAgentSource::ThreadSpawn { .. } => Some("collab_spawn".to_string()),
            SubAgentSource::Other(label) => Some(label.clone()),
        },
        SessionSource::Internal(source) => Some(source.to_string()),
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => None,
    }
}

pub(crate) fn subagent_metadata_kind(session_source: &SessionSource) -> Option<String> {
    match session_source {
        SessionSource::SubAgent(subagent_source) => Some(subagent_source.kind().to_string()),
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Internal(_)
        | SessionSource::Unknown => None,
    }
}

fn insert_header(headers: &mut ApiHeaderMap, name: &'static str, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        headers.insert(name, header_value);
    }
}

pub(crate) fn validate_extra_metadata<'a>(
    extra: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Result<(), &'static str> {
    let mut count = 0;
    for (key, value) in extra {
        count += 1;
        if count > MAX_EXTRA_METADATA_ENTRIES {
            return Err("responses_api_metadata may contain at most 16 entries");
        }
        if key.len() > MAX_EXTRA_METADATA_KEY_BYTES || !valid_extra_metadata_key(key) {
            return Err("responses_api_metadata keys must be short ASCII identifiers");
        }
        if RESERVED_METADATA_KEYS.contains(&key.as_str())
            && !BACKWARD_COMPATIBLE_RESERVED_METADATA_KEYS.contains(&key.as_str())
        {
            return Err("responses_api_metadata contains a reserved key");
        }
        if value.len() > MAX_EXTRA_METADATA_VALUE_BYTES {
            return Err("responses_api_metadata values may contain at most 128 bytes");
        }
    }
    Ok(())
}

pub(crate) fn filter_extra_metadata(
    extra: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    extra
        .into_iter()
        .filter(|(key, _)| !RESERVED_METADATA_KEYS.contains(&key.as_str()))
        .collect()
}

fn valid_extra_metadata_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn non_empty_workspaces(
    workspaces: &BTreeMap<String, TurnMetadataWorkspace>,
) -> Option<&BTreeMap<String, TurnMetadataWorkspace>> {
    (!workspaces.is_empty()).then_some(workspaces)
}

type Workspaces = BTreeMap<String, TurnMetadataWorkspace>;

/// Returns the transmitted workspaces only when remote URLs were trimmed.
fn bounded_turn_metadata_json(
    payload: &CodexTurnMetadataPayload<'_>,
) -> serde_json::Result<(String, Option<Workspaces>)> {
    let full = to_ascii_json_string(payload)?;
    if full.len() <= MAX_TURN_METADATA_BYTES {
        return Ok((full, None));
    }
    // Drop the entire list first, then the step ID, before touching existing metadata.
    if payload.predecessor_response_ids.is_some() || payload.sampling_request_id.is_some() {
        let mut reduced = payload.clone();
        if reduced.predecessor_response_ids.take().is_none() {
            reduced.sampling_request_id = None;
        }
        return bounded_turn_metadata_json(&reduced);
    }
    let Some(original_workspaces) = payload.workspaces else {
        return Ok((full, None));
    };

    // Reserve all non-remote metadata before fitting complete URLs. A remote must
    // never be shortened into a different repository identity.
    let mut workspaces = original_workspaces.clone();
    let mut candidates = Vec::new();
    for path in original_workspaces.keys() {
        let Some(workspace) = workspaces.get_mut(path) else {
            continue;
        };
        let Some(remotes) = workspace.associated_remote_urls.take() else {
            continue;
        };
        if remotes.is_empty() {
            workspace.associated_remote_urls = Some(remotes);
            continue;
        }
        let without_remotes_len = to_ascii_json_string(workspace)?.len();
        workspace.associated_remote_urls = Some(BTreeMap::new());
        let first_map_overhead = to_ascii_json_string(workspace)?.len() - without_remotes_len;
        workspace.associated_remote_urls = None;
        for (name, url) in remotes {
            // [name,url] and name:url differ by the two array delimiters.
            let entry_len = to_ascii_json_string(&(&name, &url))?.len() - 2;
            candidates.push((path.as_str(), name, url, entry_len, first_map_overhead));
        }
    }
    let mut projected_len = to_ascii_json_string(&CodexTurnMetadataPayload {
        workspaces: Some(&workspaces),
        ..payload.clone()
    })?
    .len();
    if projected_len > MAX_TURN_METADATA_BYTES || candidates.is_empty() {
        return Ok((full, None));
    }
    candidates.sort_unstable_by(|a, b| {
        (a.1 != "origin")
            .cmp(&(b.1 != "origin"))
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.0.cmp(b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    for (path, name, url, entry_len, first_map_overhead) in candidates {
        let Some(workspace) = workspaces.get_mut(path) else {
            continue;
        };
        let overhead = match &workspace.associated_remote_urls {
            Some(_) => 1,
            None => first_map_overhead,
        };
        if entry_len + overhead <= MAX_TURN_METADATA_BYTES - projected_len {
            projected_len += entry_len + overhead;
            workspace
                .associated_remote_urls
                .get_or_insert_default()
                .insert(name, url);
        }
    }
    let json = to_ascii_json_string(&CodexTurnMetadataPayload {
        workspaces: Some(&workspaces),
        ..payload.clone()
    })?;
    Ok((json, Some(workspaces)))
}

#[derive(Clone, Serialize)]
struct CodexTurnMetadataPayload<'a> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guardian_recorded_items: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installation_id: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_name: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_id: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_id: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_kind: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_initialization: Option<HistoryInitialization>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from_thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from_ordinal_exclusive: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_turn_id: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_turn_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampling_request_id: Option<uuid::Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    predecessor_response_ids: Option<&'a [String]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_kind: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_source: Option<&'a ThreadSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_trigger: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox_mode: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_review_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node_repl_auto_review_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node_repl_disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspaces: Option<&'a BTreeMap<String, TurnMetadataWorkspace>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_namespaces_info: Option<&'a TurnToolNamespacesInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_started_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_ingest_requested: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analytics_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction: Option<CompactionTurnMetadata>,
    #[serde(flatten)]
    extra: &'a BTreeMap<String, String>,
}

#[cfg(test)]
#[path = "responses_metadata_tests.rs"]
mod tests;
