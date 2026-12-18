use crate::accepted_lines::AcceptedLineFingerprintEventInput;
use crate::accepted_lines::accepted_line_counts_from_unified_diff;
use crate::accepted_lines::accepted_line_fingerprint_event_requests;
use crate::accepted_lines::accepted_line_repo_hash_for_cwd;
use crate::events::AppServerRpcTransport;
use crate::events::CodexAppMentionedEventRequest;
use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexAppUsedEventRequest;
use crate::events::CodexAppUsedMetadata;
use crate::events::CodexCollabAgentToolCallEventParams;
use crate::events::CodexCollabAgentToolCallEventRequest;
use crate::events::CodexCommandExecutionEventParams;
use crate::events::CodexCommandExecutionEventRequest;
use crate::events::CodexCompactionEventRequest;
use crate::events::CodexControlToolCallEventParams;
use crate::events::CodexControlToolCallEventRequest;
use crate::events::CodexCuaToolCallStartedEventParams;
use crate::events::CodexCuaToolCallStartedEventRequest;
use crate::events::CodexDynamicToolCallEventParams;
use crate::events::CodexDynamicToolCallEventRequest;
use crate::events::CodexFileChangeEventParams;
use crate::events::CodexFileChangeEventRequest;
use crate::events::CodexGoalEventRequest;
use crate::events::CodexHookRunEventRequest;
use crate::events::CodexImageGenerationEventParams;
use crate::events::CodexImageGenerationEventRequest;
use crate::events::CodexMcpToolCallEventParams;
use crate::events::CodexMcpToolCallEventRequest;
use crate::events::CodexOnboardingExternalAgentImportCompleteEventRequest;
use crate::events::CodexOnboardingExternalAgentImportCompleteMetadata;
use crate::events::CodexOnboardingExternalAgentImportFailureEventRequest;
use crate::events::CodexOnboardingExternalAgentImportFailureMetadata;
use crate::events::CodexPluginEventRequest;
use crate::events::CodexPluginInstallFailedEventRequest;
use crate::events::CodexPluginInstallFailedMetadata;
use crate::events::CodexPluginInstallRequestedEventRequest;
use crate::events::CodexPluginMeasurementEventParams;
use crate::events::CodexPluginMeasurementEventRequest;
use crate::events::CodexPluginUsedEventRequest;
use crate::events::CodexReviewEventParams;
use crate::events::CodexReviewEventRequest;
use crate::events::CodexRuntimeMetadata;
use crate::events::CodexToolItemEventBase;
use crate::events::CodexTurnEventParams;
use crate::events::CodexTurnEventRequest;
use crate::events::CodexTurnSteerEventParams;
use crate::events::CodexTurnSteerEventRequest;
use crate::events::CodexWebSearchEventParams;
use crate::events::CodexWebSearchEventRequest;
use crate::events::FinalApprovalOutcome;
use crate::events::GuardianReviewEventParams;
use crate::events::GuardianReviewEventPayload;
use crate::events::GuardianReviewEventRequest;
use crate::events::ReviewResolution;
use crate::events::ReviewStatus;
use crate::events::ReviewSubjectKind;
use crate::events::ReviewTrigger;
use crate::events::Reviewer;
use crate::events::SkillInvocationEventParams;
use crate::events::SkillInvocationEventRequest;
use crate::events::ThreadArchiveAction;
use crate::events::ThreadArchiveEvent;
use crate::events::ThreadArchiveEventParams;
use crate::events::ThreadInitializedEvent;
use crate::events::ThreadInitializedEventParams;
use crate::events::ToolEventType;
use crate::events::ToolItemFailureKind;
use crate::events::ToolItemTerminalStatus;
use crate::events::TrackEventRequest;
use crate::events::WebSearchActionKind;
use crate::events::codex_app_metadata;
use crate::events::codex_artifact_operation_event_request;
use crate::events::codex_compaction_event_params;
use crate::events::codex_goal_event_params;
use crate::events::codex_hook_run_metadata;
use crate::events::codex_plugin_install_requested_metadata;
use crate::events::codex_plugin_used_metadata;
use crate::events::plugin_state_event_type;
use crate::events::subagent_source_name;
use crate::events::subagent_thread_started_event_request;
use crate::facts::AnalyticsFact;
use crate::facts::AnalyticsJsonRpcError;
use crate::facts::AppMentionedInput;
use crate::facts::AppUsedInput;
use crate::facts::ArtifactOperationInput;
use crate::facts::CodeModeToolCallFact;
use crate::facts::CodeModeToolCallStatus;
use crate::facts::CodexCompactionEvent;
use crate::facts::CodexGoalEvent;
use crate::facts::ControlToolCallFact;
use crate::facts::ControlToolCallStatus;
use crate::facts::CustomAnalyticsFact;
use crate::facts::ElicitationType;
use crate::facts::ExternalAgentConfigImportCompletedInput;
use crate::facts::ExternalAgentConfigImportFailureInput;
use crate::facts::HookRunInput;
use crate::facts::ImagePreparationFact;
use crate::facts::ImagePreparationMetadata;
use crate::facts::InvocationType;
use crate::facts::McpToolCallElicitation;
use crate::facts::PluginInstallFailedInput;
use crate::facts::PluginInstallRequestedInput;
use crate::facts::PluginMeasurementRow;
use crate::facts::PluginMeasurementsInput;
use crate::facts::PluginState;
use crate::facts::PluginStateChangedInput;
use crate::facts::PluginUsedInput;
use crate::facts::SkillInvocationLocation;
use crate::facts::SkillInvokedInput;
use crate::facts::SubAgentThreadStartedInput;
use crate::facts::ThreadInitializationMode;
use crate::facts::TurnAnalyticsMetadata;
use crate::facts::TurnCodexError;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnProfile;
use crate::facts::TurnProfileFact;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnStatus;
use crate::facts::TurnSteerRejectionReason;
use crate::facts::TurnSteerResult;
use crate::facts::TurnTokenUsageFact;
use crate::guardian_v2::GuardianV2EventKind;
use crate::guardian_v2::GuardianV2EventParams;
use crate::guardian_v2::GuardianV2EventRequest;
use crate::mcp_runtime_refresh::McpRuntimeRefreshEvent;
use crate::mcp_runtime_refresh::McpRuntimeRefreshEventParams;
use crate::mcp_runtime_refresh::McpRuntimeRefreshEventRequest;
use crate::now_unix_millis;
use crate::now_unix_seconds;
use crate::option_i64_to_u64;
use crate::serialize_enum_as_string;
use crate::usize_to_u64;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ClientResponse;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::CollabAgentStatus;
use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::CommandAction;
use codex_app_server_protocol::CommandExecutionApprovalDecision;
use codex_app_server_protocol::CommandExecutionApprovalKind;
use codex_app_server_protocol::CommandExecutionSource;
use codex_app_server_protocol::CommandExecutionStatus;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::FileChangeApprovalDecision;
use codex_app_server_protocol::GuardianApprovalReviewAction;
use codex_app_server_protocol::GuardianApprovalReviewStatus;
use codex_app_server_protocol::InitializeParams;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::NetworkPolicyRuleAction;
use codex_app_server_protocol::PatchApplyStatus;
use codex_app_server_protocol::PatchChangeKind;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::RequestPermissionProfile;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ServerResponse;
use codex_app_server_protocol::SubAgentActivityKind;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnSteerResponse;
use codex_app_server_protocol::UserInput;
use codex_app_server_protocol::WebSearchAction;
use codex_git_utils::SanitizedGitUrl;
use codex_git_utils::get_git_origin_url;
use codex_git_utils::get_git_repo_root;
use codex_login::default_client::originator;
use codex_protocol::approvals::SANDBOX_RETRY_APPROVAL_PREFIX;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::error::CodexErrorSubreason;
use codex_protocol::items::ModelInvocationContext;
use codex_protocol::items::is_safe_plugin_relative_path;
use codex_protocol::mcp::is_node_repl_backed_connector;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SkillScope;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionsResponse as CoreRequestPermissionsResponse;
use codex_utils_path_uri::PathUri;
use sha1::Digest;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
const MAX_TOOL_RESPONSE_ENTRIES: usize = 256;
const MAX_RECENT_VOICE_SESSION_WINDOWS: usize = 16;

pub(crate) const MAX_PLUGIN_MEASUREMENTS_PER_BATCH: usize = 100;
const MAX_PLUGIN_MEASUREMENT_DIMENSIONS: usize = 8;
const MAX_PLUGIN_MEASUREMENT_IDENTIFIER_BYTES: usize = 64;

pub(crate) fn valid_plugin_measurement_identifier(value: &str) -> bool {
    let mut characters = value.chars();
    matches!(characters.next(), Some('a'..='z'))
        && value.len() <= MAX_PLUGIN_MEASUREMENT_IDENTIFIER_BYTES
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
}

pub(crate) fn valid_plugin_measurement_row(row: &PluginMeasurementRow) -> bool {
    row.number_value.is_finite()
        && valid_plugin_measurement_identifier(&row.measurement_name)
        && row.dimensions.len() <= MAX_PLUGIN_MEASUREMENT_DIMENSIONS
        && row.dimensions.iter().all(|(name, value)| {
            valid_plugin_measurement_identifier(name) && valid_plugin_measurement_identifier(value)
        })
}

// Match the fact queue capacity: analytics must not retain an unlimited number
// of incomplete turns when lifecycle facts are dropped.
const MAX_PENDING_TURNS: usize = 256;
const MAX_PENDING_MCP_RUNTIME_REFRESHES: usize = 256;

#[derive(Default)]
pub(crate) struct AnalyticsReducer {
    requests: HashMap<(u64, RequestId), RequestState>,
    turns: HashMap<String, TurnState>,
    turn_order: VecDeque<String>,
    connections: HashMap<u64, ConnectionState>,
    threads: HashMap<String, ThreadAnalyticsState>,
    tool_items_started_at_ms: HashMap<ToolItemKey, (u64, Option<ModelInvocationContext>)>,
    tool_response_states: HashMap<(String, String), ToolResponseState>,
    code_mode_cells: HashMap<String, HashMap<String, CodeModeCellState>>,
    pending_reviews: HashMap<RequestId, PendingReviewState>,
    item_review_summaries: HashMap<ToolItemKey, ItemReviewSummary>,
    // Bounded to 256 entries, keeping linear lookups small; evict the oldest entry when full.
    pending_mcp_tool_elicitations: VecDeque<(ToolItemKey, ElicitationType)>,
    pending_mcp_runtime_refreshes: VecDeque<McpRuntimeRefreshEvent>,
}

struct ConnectionState {
    app_server_client: CodexAppServerClientMetadata,
    runtime: CodexRuntimeMetadata,
}

#[derive(Default)]
struct ThreadAnalyticsState {
    connection_id: Option<u64>,
    metadata: Option<ThreadMetadataState>,
    originator: Option<String>,
    active_voice_session: Option<VoiceSessionWindow>,
    recent_voice_sessions: VecDeque<VoiceSessionWindow>,
    active_turn_id: Option<String>,
    pending_voice_handoffs: VecDeque<Option<String>>,
}

#[derive(Clone)]
struct VoiceSessionWindow {
    session_id: Option<String>,
    started_at: u64,
    closed_at: Option<u64>,
}

impl ThreadAnalyticsState {
    fn app_server_client(
        &self,
        connection_state: &ConnectionState,
    ) -> CodexAppServerClientMetadata {
        let mut app_server_client = connection_state.app_server_client.clone();
        if let Some(originator) = self.originator.as_ref() {
            app_server_client.product_client_id.clone_from(originator);
        }
        app_server_client
    }

    fn active_voice_session_id(&self) -> Option<String> {
        self.active_voice_session
            .as_ref()
            .and_then(|session| session.session_id.clone())
    }

    fn voice_session_id_at(&self, timestamp: u64) -> Option<String> {
        self.active_voice_session
            .iter()
            .chain(self.recent_voice_sessions.iter().rev())
            .find(|session| {
                session.started_at <= timestamp
                    && session
                        .closed_at
                        .is_none_or(|closed_at| timestamp <= closed_at)
            })
            .and_then(|session| session.session_id.clone())
    }
}

#[derive(Clone, Copy)]
struct AnalyticsDropSite<'a> {
    event_name: &'static str,
    thread_id: &'a str,
    turn_id: Option<&'a str>,
    review_id: Option<&'a str>,
    item_id: Option<&'a str>,
}

impl<'a> AnalyticsDropSite<'a> {
    fn guardian(input: &'a GuardianReviewEventParams) -> Self {
        Self {
            event_name: "guardian",
            thread_id: &input.thread_id,
            turn_id: Some(&input.turn_id),
            review_id: Some(&input.review_id),
            item_id: None,
        }
    }

    fn review(input: &'a PendingReviewState) -> Self {
        Self {
            event_name: "review",
            thread_id: &input.thread_id,
            turn_id: Some(&input.turn_id),
            review_id: Some(&input.review_id),
            item_id: input.item_id.as_deref(),
        }
    }

    fn compaction(input: &'a CodexCompactionEvent) -> Self {
        Self {
            event_name: "compaction",
            thread_id: &input.thread_id,
            turn_id: Some(&input.turn_id),
            review_id: None,
            item_id: None,
        }
    }

    fn goal(input: &'a CodexGoalEvent) -> Self {
        Self {
            event_name: "goal",
            thread_id: &input.thread_id,
            turn_id: input.turn_id.as_deref(),
            review_id: None,
            item_id: None,
        }
    }

    fn tool_item(
        notification: &'a codex_app_server_protocol::ItemCompletedNotification,
        item_id: &'a str,
    ) -> Self {
        Self {
            event_name: "tool item",
            thread_id: &notification.thread_id,
            turn_id: Some(&notification.turn_id),
            review_id: None,
            item_id: Some(item_id),
        }
    }

    fn cua_tool_call_started(thread_id: &'a str, turn_id: &'a str, item_id: &'a str) -> Self {
        Self {
            event_name: "CUA tool call start",
            thread_id,
            turn_id: Some(turn_id),
            review_id: None,
            item_id: Some(item_id),
        }
    }

    fn turn_steer(thread_id: &'a str) -> Self {
        Self {
            event_name: "turn steer",
            thread_id,
            turn_id: None,
            review_id: None,
            item_id: None,
        }
    }

    fn turn(thread_id: &'a str, turn_id: &'a str) -> Self {
        Self {
            event_name: "turn",
            thread_id,
            turn_id: Some(turn_id),
            review_id: None,
            item_id: None,
        }
    }
}

type ThreadContext<'a> = (
    &'a ConnectionState,
    &'a ThreadAnalyticsState,
    &'a ThreadMetadataState,
);

enum MissingAnalyticsContext {
    ThreadConnection,
    TurnConnection,
    Connection { connection_id: u64 },
    ThreadMetadata,
}

#[derive(Clone)]
struct PendingReviewState {
    thread_id: String,
    turn_id: String,
    item_id: Option<String>,
    review_id: String,
    subject_kind: ReviewSubjectKind,
    subject_name: String,
    trigger: ReviewTrigger,
    started_at_ms: u64,
    requested_additional_permissions: bool,
    requested_network_access: bool,
}

#[derive(Clone, Default)]
struct ItemReviewSummary {
    review_count: u64,
    guardian_review_count: u64,
    user_review_count: u64,
    final_approval_outcome: Option<FinalApprovalOutcome>,
    requested_additional_permissions: bool,
    requested_network_access: bool,
}

#[derive(Clone)]
struct ThreadMetadataState {
    session_id: String,
    thread_source: Option<ThreadSource>,
    initialization_mode: ThreadInitializationMode,
    subagent_source: Option<String>,
    parent_thread_id: Option<String>,
}

impl ThreadMetadataState {
    fn from_thread_metadata(
        session_id: String,
        session_source: &SessionSource,
        thread_source: Option<ThreadSource>,
        parent_thread_id: Option<String>,
        initialization_mode: ThreadInitializationMode,
    ) -> Self {
        let subagent_source = match session_source {
            SessionSource::SubAgent(subagent_source) => Some(subagent_source_name(subagent_source)),
            SessionSource::Cli
            | SessionSource::VSCode
            | SessionSource::Exec
            | SessionSource::Mcp
            | SessionSource::Custom(_)
            | SessionSource::Internal(_)
            | SessionSource::Unknown => None,
        };
        Self {
            session_id,
            thread_source,
            initialization_mode,
            subagent_source,
            parent_thread_id,
        }
    }
}

enum RequestState {
    TurnStart(PendingTurnStartState),
    TurnSteer(PendingTurnSteerState),
    ExplicitClientInterrupt(PendingTurnInterruptState),
}

struct PendingTurnStartState {
    thread_id: String,
    num_input_images: usize,
}

struct PendingTurnSteerState {
    thread_id: String,
    expected_turn_id: String,
    num_input_images: usize,
    created_at: u64,
}

struct PendingTurnInterruptState {
    turn_id: String,
    requested_at_ms: u64,
}

#[derive(Clone)]
struct CompletedTurnState {
    status: Option<TurnStatus>,
    turn_error: Option<CodexErrorInfo>,
    completed_at: u64,
    duration_ms: Option<u64>,
}

#[derive(Clone, Copy, Default)]
enum TurnDictation {
    #[default]
    NoUserInput,
    Unknown,
    Known(bool),
}

#[derive(Default)]
struct TurnState {
    connection_id: Option<u64>,
    initiating_connection_id: Option<u64>,
    thread_id: Option<String>,
    voice_session_id: Option<String>,
    num_input_images: Option<usize>,
    image_preparations: Vec<ImagePreparationMetadata>,
    resolved_config: Option<TurnResolvedConfigFact>,
    started_at: Option<u64>,
    token_usage: Option<TokenUsage>,
    profile: Option<TurnProfile>,
    completed: Option<CompletedTurnState>,
    explicit_client_interrupt_requested_at_ms: Option<u64>,
    codex_error: Option<TurnCodexError>,
    latest_diff: Option<String>,
    steer_count: usize,
    dictation: TurnDictation,
    tool_counts: TurnToolCounts,
    completed_cua_tool_item_ids: HashSet<String>,
    resource_skill_invocations: HashSet<String>,
    turn_event_emitted: bool,
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct ToolItemKey {
    thread_id: String,
    turn_id: String,
    item_id: String,
}

#[derive(Default)]
struct ToolResponseState {
    response_ids_by_call_id: HashMap<String, String>,
    cell_ids_by_child_call_id: HashMap<String, String>,
    pending_tool_events: VecDeque<TrackEventRequest>,
}

struct CodeModeCellState {
    parent_call_id: String,
    originating_response_id: Option<String>,
    closed_in_turn_id: Option<String>,
}

enum ToolEventEmission {
    ImmediateUnlessCorrelated,
    AwaitResponse,
}

#[derive(Default)]
struct TurnToolCounts {
    total: usize,
    shell_command: usize,
    file_change: usize,
    mcp_tool_call: usize,
    dynamic_tool_call: usize,
    subagent_tool_call: usize,
    subagent_tool_call_ids: HashSet<String>,
    web_search: usize,
    image_generation: usize,
}

impl TurnToolCounts {
    fn record(&mut self, item: &ThreadItemPayload) {
        match item {
            ThreadItemPayload::CommandExecution { .. } => self.shell_command += 1,
            ThreadItemPayload::FileChange { .. } => self.file_change += 1,
            ThreadItemPayload::McpToolCall { .. } => self.mcp_tool_call += 1,
            ThreadItemPayload::DynamicToolCall { .. } => self.dynamic_tool_call += 1,
            ThreadItemPayload::SubAgentActivity {
                kind: SubAgentActivityKind::Completed,
                ..
            } => return,
            ThreadItemPayload::CollabAgentToolCall { id, .. }
            | ThreadItemPayload::SubAgentActivity { id, .. } => {
                if !self.subagent_tool_call_ids.insert(id.clone()) {
                    return;
                }
                self.subagent_tool_call += 1;
            }
            ThreadItemPayload::WebSearch(_) => self.web_search += 1,
            ThreadItemPayload::ImageGeneration(_) => self.image_generation += 1,
            ThreadItemPayload::UserMessage { .. }
            | ThreadItemPayload::HookPrompt { .. }
            | ThreadItemPayload::AgentMessage { .. }
            | ThreadItemPayload::FunctionCallOutput { .. }
            | ThreadItemPayload::Plan { .. }
            | ThreadItemPayload::Reasoning { .. }
            | ThreadItemPayload::ImageView { .. }
            | ThreadItemPayload::Sleep(_)
            | ThreadItemPayload::EnteredReviewMode { .. }
            | ThreadItemPayload::ExitedReviewMode { .. }
            | ThreadItemPayload::ContextCompaction { .. } => return,
        }
        self.total += 1;
    }
}

impl AnalyticsReducer {
    fn turn_state(&mut self, turn_id: String) -> &mut TurnState {
        if !self.turns.contains_key(&turn_id) {
            // Remove stale ordering entries before evicting the oldest retained turn.
            // At capacity this may discard incomplete or pending background-tool analytics.
            self.turn_order.retain(|id| self.turns.contains_key(id));
            if self.turns.len() >= MAX_PENDING_TURNS
                && let Some(oldest) = self.turn_order.pop_front()
            {
                self.discard_turn(&oldest);
            }
            self.turn_order.push_back(turn_id.clone());
        }
        self.turns.entry(turn_id).or_default()
    }

    fn discard_turn(&mut self, turn_id: &str) {
        self.turns.remove(turn_id);
        self.tool_items_started_at_ms
            .retain(|key, _| key.turn_id != turn_id);
        self.tool_response_states
            .retain(|(_, pending_turn_id), _| pending_turn_id != turn_id);
        self.pending_reviews
            .retain(|_, review| review.turn_id != turn_id);
        self.item_review_summaries
            .retain(|key, _| key.turn_id != turn_id);
        self.pending_mcp_tool_elicitations
            .retain(|(key, _)| key.turn_id != turn_id);
    }

    pub(crate) async fn ingest(&mut self, input: AnalyticsFact, out: &mut Vec<TrackEventRequest>) {
        match input {
            AnalyticsFact::Initialize {
                connection_id,
                params,
                product_client_id,
                runtime,
                rpc_transport,
            } => {
                self.ingest_initialize(
                    connection_id,
                    params,
                    product_client_id,
                    runtime,
                    rpc_transport,
                );
            }
            AnalyticsFact::ClientRequest {
                connection_id,
                request_id,
                request,
            } => {
                self.ingest_request(connection_id, request_id, *request);
            }
            AnalyticsFact::ExplicitClientInterruptRequest {
                connection_id,
                request_id,
                turn_id,
                requested_at_ms,
            } => {
                self.requests.insert(
                    (connection_id, request_id),
                    RequestState::ExplicitClientInterrupt(PendingTurnInterruptState {
                        turn_id,
                        requested_at_ms,
                    }),
                );
            }
            AnalyticsFact::ClientResponse {
                connection_id,
                request_id,
                response,
                thread_originator,
            } => {
                if let Some(response) = response.into_client_response(request_id) {
                    self.ingest_response(connection_id, response, thread_originator, out)
                        .await;
                }
            }
            AnalyticsFact::ErrorResponse {
                connection_id,
                request_id,
                error: _,
                error_type,
            } => {
                self.ingest_error_response(connection_id, request_id, error_type, out);
            }
            AnalyticsFact::Notification(notification) => {
                self.ingest_notification(*notification, out).await;
            }
            AnalyticsFact::ServerRequest {
                connection_id,
                request,
            } => {
                self.ingest_server_request(connection_id, *request);
            }
            AnalyticsFact::ServerResponse {
                completed_at_ms,
                response,
            } => {
                self.ingest_server_response(completed_at_ms, *response, out);
            }
            AnalyticsFact::EffectivePermissionsApprovalResponse {
                completed_at_ms,
                request_id,
                response,
            } => {
                self.ingest_effective_permissions_approval_response(
                    completed_at_ms,
                    request_id,
                    *response,
                    out,
                );
            }
            AnalyticsFact::ServerRequestAborted {
                completed_at_ms,
                request_id,
            } => {
                self.ingest_server_request_aborted(completed_at_ms, request_id, out);
            }
            AnalyticsFact::RealtimeHandoffRequested { thread_id } => {
                let thread = self.threads.entry(thread_id).or_default();
                // ThreadRealtimeStarted already attributes an active turn; only a new turn
                // needs the handoff queued after the realtime session closes.
                if thread.active_turn_id.is_none() {
                    thread
                        .pending_voice_handoffs
                        .push_back(thread.active_voice_session_id());
                }
            }
            AnalyticsFact::RealtimeSessionStarted {
                thread_id,
                realtime_session_id,
                started_at,
            } => {
                self.start_voice_session(thread_id, realtime_session_id, started_at);
            }
            AnalyticsFact::RealtimeSessionUpdated {
                thread_id,
                realtime_session_id,
            } => {
                self.set_active_voice_session_id(thread_id, Some(realtime_session_id));
            }
            AnalyticsFact::RealtimeSessionClosed {
                thread_id,
                closed_at,
            } => {
                self.close_voice_session(&thread_id, closed_at);
            }
            AnalyticsFact::Custom(input) => match input {
                CustomAnalyticsFact::ArtifactOperation(input) => {
                    self.ingest_artifact_operation(input, out);
                }
                CustomAnalyticsFact::CodeModeToolCall(input) => {
                    self.ingest_code_mode_tool_call(input, out);
                }
                CustomAnalyticsFact::ControlToolCall(input) => {
                    self.ingest_control_tool_call(input, out);
                }
                CustomAnalyticsFact::SubAgentThreadStarted(input) => {
                    self.ingest_subagent_thread_started(input, out);
                }
                CustomAnalyticsFact::Compaction(input) => {
                    self.ingest_compaction(*input, out);
                }
                CustomAnalyticsFact::Goal(input) => {
                    self.ingest_goal(*input, out);
                }
                CustomAnalyticsFact::ModelFallback {
                    event,
                    occurred_at_ms,
                } => {
                    let turn_connection_id = self
                        .turns
                        .get(&event.turn_id)
                        .filter(|turn| turn.thread_id.as_ref() == Some(&event.thread_id))
                        .and_then(|turn| turn.initiating_connection_id);
                    let drop_site = AnalyticsDropSite {
                        event_name: crate::model_fallback::EVENT_TYPE,
                        ..AnalyticsDropSite::turn(&event.thread_id, &event.turn_id)
                    };
                    // A skipped decision can precede the start response. Retry phases always
                    // follow it. After eviction, never attribute them to a resumed client.
                    if turn_connection_id.is_none()
                        && !matches!(event.phase, crate::ModelFallbackPhase::Evaluated { .. })
                    {
                        warn_missing_analytics_context(
                            &drop_site,
                            MissingAnalyticsContext::TurnConnection,
                        );
                        return;
                    }
                    if let Some((connection, thread, metadata)) =
                        self.context_or_warn(drop_site, turn_connection_id)
                    {
                        out.push(TrackEventRequest::ModelFallback(Box::new(
                            crate::model_fallback::ModelFallbackEventRequest {
                                event_type: crate::model_fallback::EVENT_TYPE,
                                event_params: crate::model_fallback::ModelFallbackEventParams {
                                    schema_version: 1,
                                    occurred_at_ms,
                                    session_id: metadata.session_id.clone(),
                                    app_server_client: thread.app_server_client(connection),
                                    runtime: connection.runtime.clone(),
                                    event: *event,
                                },
                            },
                        )));
                    }
                }
                CustomAnalyticsFact::ThreadHintStatus(input) => {
                    if let Some((connection, thread, metadata)) =
                        self.thread_context_or_warn(AnalyticsDropSite {
                            event_name: "codex_thread_hint_status",
                            thread_id: &input.thread_id,
                            turn_id: None,
                            review_id: None,
                            item_id: None,
                        })
                    {
                        out.push(TrackEventRequest::ThreadHintStatus(Box::new(
                            crate::thread_hint::ThreadHintStatusEventRequest {
                                event_type: "codex_thread_hint_status",
                                event_params: crate::thread_hint::ThreadHintStatusEventParams {
                                    thread_id: input.thread_id,
                                    session_id: metadata.session_id.clone(),
                                    app_server_client: thread.app_server_client(connection),
                                    runtime: connection.runtime.clone(),
                                    thread_source: metadata.thread_source.clone(),
                                    subagent_source: metadata.subagent_source.clone(),
                                    parent_thread_id: metadata.parent_thread_id.clone(),
                                    status: input.status,
                                    occurred_at_ms: input.occurred_at_ms,
                                },
                            },
                        )));
                    }
                }
                CustomAnalyticsFact::McpRuntimeRefresh(input) => {
                    self.ingest_mcp_runtime_refresh(*input, out);
                }
                CustomAnalyticsFact::GuardianV2(input) => {
                    let event_type = match &input.kind {
                        GuardianV2EventKind::Classification { .. } => {
                            "codex_guardian_v2_classification"
                        }
                        GuardianV2EventKind::FastDecision { .. } => {
                            "codex_guardian_v2_fast_decision"
                        }
                    };
                    if let Some((connection, thread, metadata)) =
                        self.thread_context_or_warn(AnalyticsDropSite {
                            event_name: event_type,
                            thread_id: &input.thread_id,
                            turn_id: Some(&input.turn_id),
                            review_id: None,
                            item_id: input.item_id.as_deref(),
                        })
                    {
                        out.push(TrackEventRequest::GuardianV2(Box::new(
                            GuardianV2EventRequest {
                                event_type,
                                event_params: GuardianV2EventParams {
                                    session_id: metadata.session_id.clone(),
                                    app_server_client: thread.app_server_client(connection),
                                    runtime: connection.runtime.clone(),
                                    thread_source: metadata.thread_source.clone(),
                                    subagent_source: metadata.subagent_source.clone(),
                                    parent_thread_id: metadata.parent_thread_id.clone(),
                                    guardian_v2: *input,
                                },
                            },
                        )));
                    }
                }
                CustomAnalyticsFact::GuardianReview(input) => {
                    self.ingest_guardian_review(*input, out);
                }
                CustomAnalyticsFact::TurnResolvedConfig(input) => {
                    self.ingest_turn_resolved_config(*input, out).await;
                }
                CustomAnalyticsFact::TurnTokenUsage(input) => {
                    self.ingest_turn_token_usage(*input, out).await;
                }
                CustomAnalyticsFact::TurnProfile(input) => {
                    self.ingest_turn_profile(*input, out).await;
                }
                CustomAnalyticsFact::TurnCodexError(input) => {
                    self.ingest_turn_codex_error(*input);
                }
                CustomAnalyticsFact::AcceptedUserInput {
                    turn_id,
                    used_dictation,
                } => {
                    let state = self.turn_state(turn_id);
                    state.dictation = match (state.dictation, used_dictation) {
                        (TurnDictation::Known(true), _) | (_, Some(true)) => {
                            TurnDictation::Known(true)
                        }
                        (TurnDictation::Unknown, _) | (_, None) => TurnDictation::Unknown,
                        (_, Some(false)) => TurnDictation::Known(false),
                    };
                }
                CustomAnalyticsFact::ImagePreparation(input) => {
                    self.ingest_image_preparation(*input);
                }
                CustomAnalyticsFact::SkillInvoked(input) => {
                    self.ingest_skill_invoked(input, out).await;
                }
                CustomAnalyticsFact::AppMentioned(input) => {
                    self.ingest_app_mentioned(input, out);
                }
                CustomAnalyticsFact::AppUsed(input) => {
                    self.ingest_app_used(input, out);
                }
                CustomAnalyticsFact::McpToolCallElicitation(input) => {
                    let McpToolCallElicitation {
                        thread_id,
                        turn_id,
                        item_id,
                        elicitation_type,
                    } = input;
                    let key = ToolItemKey {
                        thread_id,
                        turn_id,
                        item_id,
                    };
                    if self
                        .pending_mcp_tool_elicitations
                        .iter()
                        .any(|(pending, _)| pending == &key)
                    {
                        return;
                    }
                    if self.pending_mcp_tool_elicitations.len() >= MAX_TOOL_RESPONSE_ENTRIES {
                        self.pending_mcp_tool_elicitations.pop_front();
                        tracing::warn!(
                            "expiring oldest MCP elicitation classification: state is full"
                        );
                    }
                    self.pending_mcp_tool_elicitations
                        .push_back((key, elicitation_type));
                }
                CustomAnalyticsFact::HookRun(input) => {
                    self.ingest_hook_run(input, out);
                }
                CustomAnalyticsFact::PluginUsed(input) => {
                    self.ingest_plugin_used(input, out);
                }
                CustomAnalyticsFact::PluginInstallRequested(input) => {
                    self.ingest_plugin_install_requested(input, out);
                }
                CustomAnalyticsFact::PluginStateChanged(input) => {
                    self.ingest_plugin_state_changed(input, out);
                }
                CustomAnalyticsFact::PluginInstallFailed(input) => {
                    self.ingest_plugin_install_failed(input, out);
                }
                CustomAnalyticsFact::PluginMeasurements(input) => {
                    self.ingest_plugin_measurements(input, out);
                }
                CustomAnalyticsFact::ExternalAgentConfigImportCompleted(input) => {
                    self.ingest_external_agent_config_import_completed(input, out);
                }
                CustomAnalyticsFact::ExternalAgentConfigImportFailure(input) => {
                    self.ingest_external_agent_config_import_failure(input, out);
                }
            },
        }
    }

    fn ingest_artifact_operation(
        &mut self,
        input: ArtifactOperationInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        out.push(TrackEventRequest::ArtifactOperation(
            codex_artifact_operation_event_request(input.tracking, input.operation),
        ));
    }

    fn ingest_code_mode_tool_call(
        &mut self,
        input: CodeModeToolCallFact,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let thread_id = match &input {
            CodeModeToolCallFact::CellStarted { thread_id, .. }
            | CodeModeToolCallFact::ChildStarted { thread_id, .. }
            | CodeModeToolCallFact::CellClosed { thread_id, .. }
            | CodeModeToolCallFact::SamplingResponseCompleted { thread_id, .. }
            | CodeModeToolCallFact::Completed { thread_id, .. } => thread_id,
        };
        let has_thread_context = self.threads.get(thread_id).is_some_and(|thread| {
            thread.metadata.is_some()
                && self
                    .thread_connection_id(thread_id)
                    .is_some_and(|connection_id| self.connections.contains_key(&connection_id))
        });
        if !has_thread_context {
            return;
        }

        match input {
            CodeModeToolCallFact::CellStarted {
                thread_id,
                turn_id,
                call_id,
                cell_id,
            } => {
                let cells = self.code_mode_cells.entry(thread_id.clone()).or_default();
                if cells.contains_key(&cell_id) || cells.len() < MAX_TOOL_RESPONSE_ENTRIES {
                    let originating_response_id = self
                        .tool_response_states
                        .get(&(thread_id, turn_id))
                        .and_then(|state| state.response_ids_by_call_id.get(&call_id))
                        .cloned();
                    cells.insert(
                        cell_id,
                        CodeModeCellState {
                            parent_call_id: call_id,
                            originating_response_id,
                            closed_in_turn_id: None,
                        },
                    );
                }
            }
            CodeModeToolCallFact::ChildStarted {
                thread_id,
                turn_id,
                call_id,
                cell_id,
            } => {
                if self
                    .code_mode_cells
                    .get(&thread_id)
                    .is_some_and(|cells| cells.contains_key(&cell_id))
                {
                    let state = self
                        .tool_response_states
                        .entry((thread_id, turn_id))
                        .or_default();
                    if state.cell_ids_by_child_call_id.contains_key(&call_id)
                        || state.cell_ids_by_child_call_id.len() < MAX_TOOL_RESPONSE_ENTRIES
                    {
                        state.cell_ids_by_child_call_id.insert(call_id, cell_id);
                    }
                }
            }
            CodeModeToolCallFact::CellClosed {
                thread_id,
                turn_id,
                cell_id,
            } => {
                if let Some(cell) = self
                    .code_mode_cells
                    .get_mut(&thread_id)
                    .and_then(|cells| cells.get_mut(&cell_id))
                {
                    cell.closed_in_turn_id = Some(turn_id);
                }
            }
            CodeModeToolCallFact::SamplingResponseCompleted {
                thread_id,
                turn_id,
                response_id,
                tool_call_ids,
            } => {
                self.ingest_sampling_response_completed(
                    thread_id,
                    turn_id,
                    response_id,
                    tool_call_ids,
                    out,
                );
            }
            CodeModeToolCallFact::Completed {
                thread_id,
                turn_id,
                turn_metadata,
                call_id,
                cell_id,
                tool_name,
                started_at_ms,
                completed_at_ms,
                status,
            } => {
                let drop_site = AnalyticsDropSite {
                    event_name: "code mode tool",
                    thread_id: &thread_id,
                    turn_id: Some(&turn_id),
                    review_id: None,
                    item_id: Some(&call_id),
                };
                let Some((connection_state, thread_state, thread_metadata)) =
                    self.thread_context_or_warn(drop_site)
                else {
                    return;
                };
                let terminal_status = match status {
                    CodeModeToolCallStatus::Completed => ToolItemTerminalStatus::Completed,
                    CodeModeToolCallStatus::Failed => ToolItemTerminalStatus::Failed,
                    CodeModeToolCallStatus::Interrupted => ToolItemTerminalStatus::Interrupted,
                };
                let success = status == CodeModeToolCallStatus::Completed;
                let mut base = tool_item_base(
                    &thread_id,
                    &turn_id,
                    call_id,
                    tool_name.clone(),
                    ToolItemOutcome {
                        terminal_status,
                        failure_kind: (status == CodeModeToolCallStatus::Failed)
                            .then_some(ToolItemFailureKind::ToolError),
                        execution_duration_ms: observed_duration_ms(started_at_ms, completed_at_ms),
                    },
                    ToolItemContext {
                        started_at_ms,
                        completed_at_ms,
                        connection_state,
                        thread_state,
                        thread_metadata,
                        review_summary: None,
                    },
                );
                base.cell_id = cell_id;
                let event = TrackEventRequest::DynamicToolCall(CodexDynamicToolCallEventRequest {
                    event_type: "codex_dynamic_tool_call_event",
                    event_params: CodexDynamicToolCallEventParams {
                        base,
                        dynamic_tool_name: tool_name,
                        success: Some(success),
                        output_content_item_count: None,
                        output_text_item_count: None,
                        output_image_item_count: None,
                        output_audio_item_count: None,
                    },
                });
                let counts = &mut self.turn_state(turn_id.clone()).tool_counts;
                counts.total += 1;
                counts.dynamic_tool_call += 1;
                self.record_tool_event(
                    &thread_id,
                    &turn_id,
                    Some(turn_metadata.as_ref()),
                    event,
                    ToolEventEmission::AwaitResponse,
                    out,
                );
            }
        }
    }

    fn ingest_control_tool_call(
        &mut self,
        input: ControlToolCallFact,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let ControlToolCallFact {
            thread_id,
            turn_id,
            turn_metadata,
            call_id,
            cell_id,
            tool_name,
            started_at_ms,
            completed_at_ms,
            status,
        } = input;
        let drop_site = AnalyticsDropSite {
            event_name: "control tool",
            thread_id: &thread_id,
            turn_id: Some(&turn_id),
            review_id: None,
            item_id: Some(&call_id),
        };
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(drop_site)
        else {
            return;
        };
        let mut base = tool_item_base(
            &thread_id,
            &turn_id,
            call_id,
            tool_name,
            ToolItemOutcome {
                terminal_status: match status {
                    ControlToolCallStatus::Completed => ToolItemTerminalStatus::Completed,
                    ControlToolCallStatus::Failed => ToolItemTerminalStatus::Failed,
                    ControlToolCallStatus::Rejected => ToolItemTerminalStatus::Rejected,
                    ControlToolCallStatus::Interrupted => ToolItemTerminalStatus::Interrupted,
                },
                failure_kind: match status {
                    ControlToolCallStatus::Failed => Some(ToolItemFailureKind::ToolError),
                    ControlToolCallStatus::Rejected => Some(ToolItemFailureKind::PolicyForbidden),
                    ControlToolCallStatus::Completed | ControlToolCallStatus::Interrupted => None,
                },
                execution_duration_ms: observed_duration_ms(started_at_ms, completed_at_ms),
            },
            ToolItemContext {
                started_at_ms,
                completed_at_ms,
                connection_state,
                thread_state,
                thread_metadata,
                review_summary: None,
            },
        );
        base.cell_id = cell_id;
        let event = TrackEventRequest::ControlToolCall(CodexControlToolCallEventRequest {
            event_type: "codex_control_tool_call_event",
            event_params: CodexControlToolCallEventParams {
                base,
                success: status == ControlToolCallStatus::Completed,
            },
        });
        self.turn_state(turn_id.clone()).tool_counts.total += 1;
        self.record_tool_event(
            &thread_id,
            &turn_id,
            Some(turn_metadata.as_ref()),
            event,
            ToolEventEmission::AwaitResponse,
            out,
        );
    }

    fn ingest_sampling_response_completed(
        &mut self,
        thread_id: String,
        turn_id: String,
        response_id: String,
        tool_call_ids: Vec<String>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let turn_key = (thread_id.clone(), turn_id);
        let state = self.tool_response_states.entry(turn_key).or_default();
        for call_id in tool_call_ids {
            if state.response_ids_by_call_id.contains_key(&call_id)
                || state.response_ids_by_call_id.len() < MAX_TOOL_RESPONSE_ENTRIES
            {
                state
                    .response_ids_by_call_id
                    .insert(call_id, response_id.clone());
            }
        }
        if let Some(cells) = self.code_mode_cells.get_mut(&thread_id) {
            for cell in cells.values_mut() {
                if cell.originating_response_id.is_none()
                    && let Some(originating_response_id) =
                        state.response_ids_by_call_id.get(&cell.parent_call_id)
                {
                    cell.originating_response_id = Some(originating_response_id.clone());
                }
            }
        }

        let mut remaining = VecDeque::new();
        while let Some(mut event) = state.pending_tool_events.pop_front() {
            enrich_tool_response_event(&mut event, state, self.code_mode_cells.get(&thread_id));
            let is_subsequent_response = tool_event_base_mut(&mut event)
                .and_then(|base| base.originating_response_id.as_deref())
                .is_some_and(|originating_response_id| originating_response_id != response_id);
            if is_subsequent_response {
                if let Some(base) = tool_event_base_mut(&mut event) {
                    base.subsequent_response_id = Some(response_id.clone());
                }
                out.push(event);
            } else {
                remaining.push_back(event);
            }
        }
        state.pending_tool_events = remaining;
    }

    fn record_tool_event(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        turn_metadata: Option<&dyn TurnAnalyticsMetadata>,
        mut event: TrackEventRequest,
        emission: ToolEventEmission,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some(base) = tool_event_base_mut(&mut event) else {
            out.push(event);
            return;
        };
        base.root_turn_id = turn_metadata.and_then(TurnAnalyticsMetadata::root_turn_id);
        base.turn_trigger = turn_metadata.and_then(TurnAnalyticsMetadata::turn_trigger);
        let state = self
            .tool_response_states
            .entry((thread_id.to_string(), turn_id.to_string()))
            .or_default();
        enrich_tool_response_event(&mut event, state, self.code_mode_cells.get(thread_id));
        let is_correlated = tool_event_base_mut(&mut event)
            .is_some_and(|base| base.cell_id.is_some() || base.originating_response_id.is_some());
        if matches!(emission, ToolEventEmission::ImmediateUnlessCorrelated) && !is_correlated {
            out.push(event);
            return;
        }
        if state.pending_tool_events.len() == MAX_TOOL_RESPONSE_ENTRIES
            && let Some(oldest) = state.pending_tool_events.pop_front()
        {
            out.push(oldest);
        }
        state.pending_tool_events.push_back(event);
    }

    fn flush_pending_tool_events(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let key = (thread_id.to_string(), turn_id.to_string());
        if let Some(state) = self.tool_response_states.remove(&key) {
            out.extend(state.pending_tool_events);
        }
        let cells = self.code_mode_cells.get_mut(thread_id);
        let remove_cells = cells.is_some_and(|cells| {
            cells.retain(|_, cell| cell.closed_in_turn_id.as_deref() != Some(turn_id));
            cells.is_empty()
        });
        if remove_cells {
            self.code_mode_cells.remove(thread_id);
        }
    }

    pub(crate) fn flush(&mut self, out: &mut Vec<TrackEventRequest>) {
        for state in self.tool_response_states.values_mut() {
            out.extend(state.pending_tool_events.drain(..));
        }
    }

    pub(crate) fn flush_thread(&mut self, thread_id: &str, out: &mut Vec<TrackEventRequest>) {
        for ((pending_thread_id, _), state) in &mut self.tool_response_states {
            if pending_thread_id == thread_id {
                out.extend(state.pending_tool_events.drain(..));
            }
        }
    }

    fn ingest_initialize(
        &mut self,
        connection_id: u64,
        params: InitializeParams,
        product_client_id: String,
        runtime: CodexRuntimeMetadata,
        rpc_transport: AppServerRpcTransport,
    ) {
        self.connections.insert(
            connection_id,
            ConnectionState {
                app_server_client: CodexAppServerClientMetadata {
                    product_client_id,
                    client_name: Some(params.client_info.name),
                    client_version: Some(params.client_info.version),
                    rpc_transport,
                    experimental_api_enabled: params
                        .capabilities
                        .map(|capabilities| capabilities.experimental_api),
                },
                runtime,
            },
        );
    }

    fn ingest_subagent_thread_started(
        &mut self,
        input: SubAgentThreadStartedInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let parent_thread_id = input.parent_thread_id.clone();
        let parent_connection_id = parent_thread_id
            .as_deref()
            .and_then(|parent_thread_id| self.thread_connection_id(parent_thread_id));
        let thread_state = self.threads.entry(input.thread_id.clone()).or_default();
        thread_state
            .originator
            .get_or_insert_with(|| input.product_client_id.clone());
        if thread_state.metadata.is_none()
            || matches!(input.initialization_mode, ThreadInitializationMode::Resumed)
        {
            thread_state.metadata = Some(ThreadMetadataState {
                session_id: input.session_id.clone(),
                thread_source: input.thread_source.clone(),
                initialization_mode: input.initialization_mode,
                subagent_source: Some(subagent_source_name(&input.subagent_source)),
                parent_thread_id,
            });
        }
        if thread_state.connection_id.is_none() {
            thread_state.connection_id = parent_connection_id;
        }
        // Guardian prewarm can register lineage before parent client metadata is set.
        // Keep the existing completeness requirement for the initialization event.
        if input.client_name.is_some() && input.client_version.is_some() {
            out.push(TrackEventRequest::ThreadInitialized(
                subagent_thread_started_event_request(input),
            ));
        }
        self.flush_pending_mcp_runtime_refreshes(out);
    }

    fn ingest_mcp_runtime_refresh(
        &mut self,
        input: McpRuntimeRefreshEvent,
        out: &mut Vec<TrackEventRequest>,
    ) {
        if let Some(event) = self.mcp_runtime_refresh_request(&input) {
            out.push(event);
            return;
        }
        if self.pending_mcp_runtime_refreshes.len() >= MAX_PENDING_MCP_RUNTIME_REFRESHES {
            self.pending_mcp_runtime_refreshes.pop_front();
        }
        self.pending_mcp_runtime_refreshes.push_back(input);
    }

    fn flush_pending_mcp_runtime_refreshes(&mut self, out: &mut Vec<TrackEventRequest>) {
        let pending = std::mem::take(&mut self.pending_mcp_runtime_refreshes);
        for input in pending {
            if let Some(event) = self.mcp_runtime_refresh_request(&input) {
                out.push(event);
            } else {
                self.pending_mcp_runtime_refreshes.push_back(input);
            }
        }
    }

    fn mcp_runtime_refresh_request(
        &self,
        input: &McpRuntimeRefreshEvent,
    ) -> Option<TrackEventRequest> {
        let (connection, thread, metadata) = self
            .thread_context(&input.thread_id, /*turn_connection_id*/ None)
            .ok()?;
        Some(TrackEventRequest::McpRuntimeRefresh(Box::new(
            McpRuntimeRefreshEventRequest {
                event_type: "codex_mcp_runtime_refresh_event",
                event_params: McpRuntimeRefreshEventParams {
                    thread_id: input.thread_id.clone(),
                    session_id: metadata.session_id.clone(),
                    app_server_client: thread.app_server_client(connection),
                    runtime: connection.runtime.clone(),
                    reasons: input.reasons.clone(),
                    occurred_at_ms: input.occurred_at_ms,
                    thread_source: metadata.thread_source.clone(),
                    subagent_source: metadata.subagent_source.clone(),
                    parent_thread_id: metadata.parent_thread_id.clone(),
                },
            },
        )))
    }

    fn ingest_guardian_review(
        &mut self,
        input: GuardianReviewEventParams,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::guardian(&input))
        else {
            return;
        };
        out.push(TrackEventRequest::GuardianReview(Box::new(
            GuardianReviewEventRequest {
                event_type: "codex_guardian_review",
                event_params: GuardianReviewEventPayload {
                    session_id: thread_metadata.session_id.clone(),
                    app_server_client: thread_state.app_server_client(connection_state),
                    runtime: connection_state.runtime.clone(),
                    guardian_review: input,
                },
            },
        )));
    }

    fn ingest_request(
        &mut self,
        connection_id: u64,
        request_id: RequestId,
        request: ClientRequest,
    ) {
        match request {
            ClientRequest::TurnStart { params, .. } => {
                self.requests.insert(
                    (connection_id, request_id),
                    RequestState::TurnStart(PendingTurnStartState {
                        thread_id: params.thread_id,
                        num_input_images: num_input_images(&params.input),
                    }),
                );
            }
            ClientRequest::TurnSteer { params, .. } => {
                self.requests.insert(
                    (connection_id, request_id),
                    RequestState::TurnSteer(PendingTurnSteerState {
                        thread_id: params.thread_id,
                        expected_turn_id: params.expected_turn_id,
                        num_input_images: num_input_images(&params.input),
                        created_at: now_unix_seconds(),
                    }),
                );
            }
            _ => {}
        }
    }

    async fn ingest_turn_resolved_config(
        &mut self,
        mut input: TurnResolvedConfigFact,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let turn_id = input.turn_id.clone();
        let thread_id = input.thread_id.clone();
        let num_input_images = input.num_input_images;
        let turn_state = self.turn_state(turn_id.clone());
        turn_state.thread_id = Some(thread_id);
        turn_state.num_input_images = Some(num_input_images);
        // Keep the first received plugin inventory, including unknown or empty,
        // while the remaining resolved config continues updating.
        if let Some(initial_config) = &turn_state.resolved_config {
            input.active_plugin_ids_at_turn_start =
                initial_config.active_plugin_ids_at_turn_start.clone();
        }
        turn_state.resolved_config = Some(input);
        self.maybe_emit_turn_event(&turn_id, out).await;
    }

    async fn ingest_turn_token_usage(
        &mut self,
        input: TurnTokenUsageFact,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let turn_id = input.turn_id.clone();
        let turn_state = self.turn_state(turn_id.clone());
        turn_state.thread_id = Some(input.thread_id);
        turn_state.token_usage = Some(input.token_usage);
        self.maybe_emit_turn_event(&turn_id, out).await;
    }

    async fn ingest_turn_profile(
        &mut self,
        input: TurnProfileFact,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let TurnProfileFact { turn_id, profile } = input;
        let turn_state = self.turn_state(turn_id.clone());
        turn_state.profile = Some(profile);
        self.maybe_emit_turn_event(&turn_id, out).await;
    }

    fn ingest_turn_codex_error(&mut self, input: TurnCodexErrorFact) {
        let TurnCodexErrorFact {
            turn_id,
            thread_id,
            error,
        } = input;
        let turn_state = self.turn_state(turn_id);
        turn_state.thread_id.get_or_insert(thread_id);
        turn_state.codex_error = Some(error);
    }

    fn ingest_image_preparation(&mut self, input: ImagePreparationFact) {
        let turn_state = self.turn_state(input.turn_id);
        turn_state.image_preparations.push(input.metadata);
    }

    async fn ingest_skill_invoked(
        &mut self,
        input: SkillInvokedInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let SkillInvokedInput {
            tracking,
            invocations,
        } = input;
        for invocation in invocations {
            let (skill_id, skill_scope) = match invocation.location {
                SkillInvocationLocation::Host { path, scope } => {
                    let skill_scope = match scope {
                        SkillScope::User => "user",
                        SkillScope::Repo => "repo",
                        SkillScope::System => "system",
                        SkillScope::Admin => "admin",
                    };
                    let repo_root = path
                        .to_abs_path()
                        .ok()
                        .and_then(|path| get_git_repo_root(path.as_path()));
                    let repo_url = if let Some(root) = repo_root.as_ref() {
                        get_git_origin_url(root).await
                    } else {
                        None
                    };
                    let skill_id = skill_id_for_local_skill(
                        repo_url.as_ref().map(SanitizedGitUrl::as_str),
                        repo_root.as_deref(),
                        &path,
                        invocation.skill_name.as_str(),
                    );
                    (skill_id, Some(skill_scope.to_string()))
                }
                SkillInvocationLocation::Resource {
                    id,
                    skill_id,
                    scope,
                } => {
                    if matches!(invocation.invocation_type, InvocationType::Implicit) {
                        let turn_state = self.turn_state(tracking.turn_id.clone());
                        if !turn_state.resource_skill_invocations.insert(id.clone()) {
                            continue;
                        }
                    }
                    let skill_id = skill_id
                        .unwrap_or_else(|| format!("{:x}", sha1::Sha1::digest(id.as_bytes())));
                    let skill_scope = scope
                        .map(|scope| match scope {
                            SkillScope::User => "user",
                            SkillScope::Repo => "repo",
                            SkillScope::System => "system",
                            SkillScope::Admin => "admin",
                        })
                        .map(str::to_owned);
                    (skill_id, skill_scope)
                }
            };
            let turn = tracking.turn_metadata.as_deref();
            out.push(TrackEventRequest::SkillInvocation(
                SkillInvocationEventRequest {
                    event_type: "skill_invocation",
                    skill_id,
                    skill_name: invocation.skill_name.clone(),
                    event_params: SkillInvocationEventParams {
                        turn_trigger: turn.and_then(TurnAnalyticsMetadata::turn_trigger),
                        thread_id: Some(tracking.thread_id.clone()),
                        turn_id: Some(tracking.turn_id.clone()),
                        voice_session_id: self
                            .turns
                            .get(&tracking.turn_id)
                            .and_then(|turn| turn.voice_session_id.clone()),
                        invoke_type: Some(invocation.invocation_type),
                        model_slug: Some(tracking.model_slug.clone()),
                        product_client_id: Some(tracking.product_client_id.clone()),
                        skill_scope,
                        plugin_id: invocation.plugin_id,
                        remote_plugin_id: invocation.remote_plugin_id,
                    },
                },
            ));
        }
    }

    fn ingest_app_mentioned(&mut self, input: AppMentionedInput, out: &mut Vec<TrackEventRequest>) {
        let AppMentionedInput { tracking, mentions } = input;
        out.extend(mentions.into_iter().map(|mention| {
            let event_params = codex_app_metadata(&tracking, mention);
            TrackEventRequest::AppMentioned(CodexAppMentionedEventRequest {
                event_type: "codex_app_mentioned",
                event_params,
            })
        }));
    }

    fn ingest_app_used(&mut self, input: AppUsedInput, out: &mut Vec<TrackEventRequest>) {
        let AppUsedInput {
            tracking,
            app,
            elicitation_type,
        } = input;
        let event_params = CodexAppUsedMetadata {
            app: codex_app_metadata(&tracking, app),
            voice_session_id: self
                .turns
                .get(&tracking.turn_id)
                .and_then(|turn| turn.voice_session_id.clone()),
            elicitation_type,
        };
        out.push(TrackEventRequest::AppUsed(CodexAppUsedEventRequest {
            event_type: "codex_app_used",
            event_params,
        }));
    }

    fn ingest_hook_run(&mut self, input: HookRunInput, out: &mut Vec<TrackEventRequest>) {
        let HookRunInput { tracking, hook } = input;
        out.push(TrackEventRequest::HookRun(CodexHookRunEventRequest {
            event_type: "codex_hook_run",
            event_params: codex_hook_run_metadata(&tracking, hook),
        }));
    }

    fn ingest_plugin_used(&mut self, input: PluginUsedInput, out: &mut Vec<TrackEventRequest>) {
        let PluginUsedInput { tracking, plugin } = input;
        out.push(TrackEventRequest::PluginUsed(CodexPluginUsedEventRequest {
            event_type: "codex_plugin_used",
            event_params: codex_plugin_used_metadata(&tracking, plugin),
        }));
    }

    fn ingest_plugin_install_requested(
        &mut self,
        input: PluginInstallRequestedInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let PluginInstallRequestedInput { tracking, request } = input;
        out.push(TrackEventRequest::PluginInstallRequested(
            CodexPluginInstallRequestedEventRequest {
                event_type: "codex_plugin_install_requested",
                event_params: codex_plugin_install_requested_metadata(&tracking, request),
            },
        ));
    }

    fn ingest_plugin_state_changed(
        &mut self,
        input: PluginStateChangedInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let PluginStateChangedInput { plugin, state } = input;
        let event = CodexPluginEventRequest {
            event_type: plugin_state_event_type(&state),
            event_params: plugin.into(),
        };
        out.push(match state {
            PluginState::Installed => TrackEventRequest::PluginInstalled(event),
            PluginState::Uninstalled => TrackEventRequest::PluginUninstalled(event),
            PluginState::Enabled => TrackEventRequest::PluginEnabled(event),
            PluginState::Disabled => TrackEventRequest::PluginDisabled(event),
        });
    }

    fn ingest_plugin_install_failed(
        &mut self,
        input: PluginInstallFailedInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let PluginInstallFailedInput {
            plugin,
            source,
            error_type,
            sub_error_type,
        } = input;
        out.push(TrackEventRequest::PluginInstallFailed(
            CodexPluginInstallFailedEventRequest {
                event_type: "codex_plugin_install_failed",
                event_params: CodexPluginInstallFailedMetadata {
                    plugin: plugin.into(),
                    source,
                    error_type,
                    sub_error_type,
                },
            },
        ));
    }

    fn ingest_external_agent_config_import_completed(
        &mut self,
        input: ExternalAgentConfigImportCompletedInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        out.push(TrackEventRequest::ExternalAgentConfigImportCompleted(
            CodexOnboardingExternalAgentImportCompleteEventRequest {
                event_type: "codex_onboarding_external_agent_import_complete",
                event_params: CodexOnboardingExternalAgentImportCompleteMetadata {
                    import_id: input.import_id,
                    source: input.source,
                    provider_id: input.provider_id,
                    item_type: input.item_type,
                    success_count: input.success_count,
                    failed_count: input.failed_count,
                    product_client_id: Some(originator().value),
                },
            },
        ));
    }

    fn ingest_external_agent_config_import_failure(
        &mut self,
        input: ExternalAgentConfigImportFailureInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        out.push(TrackEventRequest::ExternalAgentConfigImportFailure(
            CodexOnboardingExternalAgentImportFailureEventRequest {
                event_type: "codex_onboarding_external_agent_import_failure",
                event_params: CodexOnboardingExternalAgentImportFailureMetadata {
                    import_id: input.import_id,
                    source: input.source,
                    provider_id: input.provider_id,
                    item_type: input.item_type,
                    failure_stage: input.failure_stage,
                    error_type: input.error_type,
                    sub_error_type: input.sub_error_type,
                    product_client_id: Some(originator().value),
                },
            },
        ));
    }

    async fn ingest_response(
        &mut self,
        connection_id: u64,
        response: ClientResponse,
        thread_originator: Option<String>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        match response {
            ClientResponse::ThreadStart { response, .. } => {
                self.emit_thread_initialized(
                    connection_id,
                    response.thread,
                    response.model,
                    ThreadInitializationMode::New,
                    thread_originator,
                    out,
                );
            }
            ClientResponse::ThreadResume { response, .. } => {
                self.emit_thread_initialized(
                    connection_id,
                    response.thread,
                    response.model,
                    ThreadInitializationMode::Resumed,
                    thread_originator,
                    out,
                );
            }
            ClientResponse::ThreadFork { response, .. } => {
                self.emit_thread_initialized(
                    connection_id,
                    response.thread,
                    response.model,
                    ThreadInitializationMode::Forked,
                    thread_originator,
                    out,
                );
            }
            ClientResponse::TurnStart {
                request_id,
                response,
            } => {
                let turn_id = response.turn.id;
                let Some(RequestState::TurnStart(pending_request)) =
                    self.requests.remove(&(connection_id, request_id))
                else {
                    return;
                };
                let turn_state = self.turn_state(turn_id.clone());
                // A second turn/start can steer the same turn without owning its fallback.
                turn_state
                    .initiating_connection_id
                    .get_or_insert(connection_id);
                turn_state.connection_id = Some(connection_id);
                turn_state.thread_id = Some(pending_request.thread_id);
                turn_state.num_input_images = Some(pending_request.num_input_images);
                self.maybe_emit_turn_event(&turn_id, out).await;
            }
            ClientResponse::TurnSteer {
                request_id,
                response,
            } => {
                self.ingest_turn_steer_response(connection_id, request_id, response, out);
            }
            ClientResponse::TurnInterrupt { request_id, .. } => {
                let Some(RequestState::ExplicitClientInterrupt(pending_request)) =
                    self.requests.remove(&(connection_id, request_id))
                else {
                    return;
                };
                let turn_id = pending_request.turn_id;
                let turn_state = self.turn_state(turn_id.clone());
                let earliest_requested_at_ms = turn_state
                    .explicit_client_interrupt_requested_at_ms
                    .get_or_insert(pending_request.requested_at_ms);
                *earliest_requested_at_ms =
                    (*earliest_requested_at_ms).min(pending_request.requested_at_ms);
                self.maybe_emit_turn_event(&turn_id, out).await;
            }
            _ => {}
        }
    }

    fn ingest_server_request(&mut self, _connection_id: u64, request: ServerRequest) {
        match request {
            ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
                let is_stdin_review = match params.kind {
                    CommandExecutionApprovalKind::WriteStdin => true,
                    CommandExecutionApprovalKind::Command
                    | CommandExecutionApprovalKind::HumanCommand => false,
                };
                let is_network_access_review = params.network_approval_context.is_some();
                let requested_network_access = is_network_access_review
                    || params
                        .proposed_network_policy_amendments
                        .as_ref()
                        .is_some_and(|amendments| !amendments.is_empty())
                    || params
                        .additional_permissions
                        .as_ref()
                        .and_then(|permissions| permissions.network.as_ref())
                        .and_then(|network| network.enabled)
                        .unwrap_or(false);
                let requested_additional_permissions = params.additional_permissions.is_some();
                let is_retry = params
                    .approval_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with(SANDBOX_RETRY_APPROVAL_PREFIX));
                let trigger = if is_stdin_review {
                    ReviewTrigger::Initial
                } else if params.kind != CommandExecutionApprovalKind::HumanCommand
                    && params.approval_id.is_some()
                    && !is_retry
                {
                    ReviewTrigger::ExecveIntercept
                } else if requested_network_access {
                    ReviewTrigger::NetworkPolicyDenial
                } else if is_retry || requested_additional_permissions {
                    ReviewTrigger::SandboxDenial
                } else {
                    ReviewTrigger::Initial
                };
                let Some(started_at_ms) = option_i64_to_u64(Some(params.started_at_ms)) else {
                    return;
                };
                self.turn_state(params.turn_id.clone()).thread_id = Some(params.thread_id.clone());
                self.pending_reviews.insert(
                    request_id.clone(),
                    PendingReviewState {
                        thread_id: params.thread_id,
                        turn_id: params.turn_id,
                        item_id: Some(params.item_id),
                        review_id: user_review_id(&request_id),
                        subject_kind: if is_stdin_review {
                            ReviewSubjectKind::WriteStdin
                        } else if is_network_access_review {
                            ReviewSubjectKind::NetworkAccess
                        } else {
                            ReviewSubjectKind::CommandExecution
                        },
                        subject_name: if is_stdin_review {
                            "write_stdin".to_string()
                        } else if is_network_access_review {
                            "network_access".to_string()
                        } else {
                            "command_execution".to_string()
                        },
                        trigger,
                        started_at_ms,
                        requested_additional_permissions,
                        requested_network_access,
                    },
                );
            }
            ServerRequest::FileChangeRequestApproval { request_id, params } => {
                let requested_additional_permissions = params.grant_root.is_some();
                let Some(started_at_ms) = option_i64_to_u64(Some(params.started_at_ms)) else {
                    return;
                };
                self.turn_state(params.turn_id.clone()).thread_id = Some(params.thread_id.clone());
                self.pending_reviews.insert(
                    request_id.clone(),
                    PendingReviewState {
                        thread_id: params.thread_id,
                        turn_id: params.turn_id,
                        item_id: Some(params.item_id),
                        review_id: user_review_id(&request_id),
                        subject_kind: ReviewSubjectKind::FileChange,
                        subject_name: "apply_patch".to_string(),
                        trigger: if requested_additional_permissions {
                            ReviewTrigger::SandboxDenial
                        } else {
                            ReviewTrigger::Initial
                        },
                        started_at_ms,
                        requested_additional_permissions,
                        requested_network_access: false,
                    },
                );
            }
            ServerRequest::PermissionsRequestApproval { request_id, params } => {
                let requested_network_access = params
                    .permissions
                    .network
                    .as_ref()
                    .and_then(|network| network.enabled)
                    .unwrap_or(false);
                let requested_additional_permissions =
                    requested_network_access || params.permissions.file_system.is_some();
                let trigger = if requested_network_access {
                    ReviewTrigger::NetworkPolicyDenial
                } else if requested_additional_permissions {
                    ReviewTrigger::SandboxDenial
                } else {
                    ReviewTrigger::Initial
                };
                let Some(started_at_ms) = option_i64_to_u64(Some(params.started_at_ms)) else {
                    return;
                };
                self.turn_state(params.turn_id.clone()).thread_id = Some(params.thread_id.clone());
                self.pending_reviews.insert(
                    request_id.clone(),
                    PendingReviewState {
                        thread_id: params.thread_id,
                        turn_id: params.turn_id,
                        item_id: Some(params.item_id),
                        review_id: user_review_id(&request_id),
                        subject_kind: ReviewSubjectKind::Permissions,
                        subject_name: "permissions".to_string(),
                        trigger,
                        started_at_ms,
                        requested_additional_permissions,
                        requested_network_access,
                    },
                );
            }
            _ => {}
        }
    }

    fn ingest_server_response(
        &mut self,
        completed_at_ms: u64,
        response: ServerResponse,
        out: &mut Vec<TrackEventRequest>,
    ) {
        match response {
            ServerResponse::CommandExecutionRequestApproval {
                request_id,
                response,
            } => {
                let Some(pending_review) = self.pending_reviews.remove(&request_id) else {
                    return;
                };
                let (status, resolution) = command_execution_review_result(response.decision);
                self.emit_review_event(
                    pending_review,
                    Reviewer::User,
                    status,
                    resolution,
                    completed_at_ms,
                    out,
                );
            }
            ServerResponse::FileChangeRequestApproval {
                request_id,
                response,
            } => {
                let Some(pending_review) = self.pending_reviews.remove(&request_id) else {
                    return;
                };
                let (status, resolution) = file_change_review_result(response.decision);
                self.emit_review_event(
                    pending_review,
                    Reviewer::User,
                    status,
                    resolution,
                    completed_at_ms,
                    out,
                );
            }
            _ => {}
        }
    }

    fn ingest_effective_permissions_approval_response(
        &mut self,
        completed_at_ms: u64,
        request_id: RequestId,
        response: CoreRequestPermissionsResponse,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some(pending_review) = self.pending_reviews.remove(&request_id) else {
            return;
        };
        let (status, resolution) = effective_permissions_review_result(&response);
        self.emit_review_event(
            pending_review,
            Reviewer::User,
            status,
            resolution,
            completed_at_ms,
            out,
        );
    }

    fn ingest_server_request_aborted(
        &mut self,
        completed_at_ms: u64,
        request_id: RequestId,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some(pending_review) = self.pending_reviews.remove(&request_id) else {
            return;
        };
        self.emit_review_event(
            pending_review,
            Reviewer::User,
            ReviewStatus::Aborted,
            ReviewResolution::None,
            completed_at_ms,
            out,
        );
    }

    fn ingest_error_response(
        &mut self,
        connection_id: u64,
        request_id: RequestId,
        error_type: Option<AnalyticsJsonRpcError>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some(request) = self.requests.remove(&(connection_id, request_id)) else {
            return;
        };
        self.ingest_request_error_response(connection_id, request, error_type, out);
    }

    fn ingest_request_error_response(
        &mut self,
        connection_id: u64,
        request: RequestState,
        error_type: Option<AnalyticsJsonRpcError>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        match request {
            RequestState::TurnStart(_) => {}
            RequestState::TurnSteer(pending_request) => {
                self.ingest_turn_steer_error_response(
                    connection_id,
                    pending_request,
                    error_type,
                    out,
                );
            }
            RequestState::ExplicitClientInterrupt(_) => {}
        }
    }

    fn ingest_turn_steer_error_response(
        &mut self,
        connection_id: u64,
        pending_request: PendingTurnSteerState,
        error_type: Option<AnalyticsJsonRpcError>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        self.emit_turn_steer_event(
            connection_id,
            pending_request,
            /*accepted_turn_id*/ None,
            TurnSteerResult::Rejected,
            rejection_reason_from_error_type(error_type),
            out,
        );
    }

    fn thread_archive_event_params(
        &self,
        thread_id: String,
        action: ThreadArchiveAction,
    ) -> ThreadArchiveEventParams {
        let thread_state = self.threads.get(&thread_id);
        let connection_state = self
            .thread_connection_id(&thread_id)
            .and_then(|connection_id| self.connections.get(&connection_id));
        let thread_metadata = thread_state.and_then(|thread_state| thread_state.metadata.as_ref());

        ThreadArchiveEventParams {
            thread_id,
            action,
            occurred_at_ms: now_unix_millis(),
            app_server_client: thread_state
                .zip(connection_state)
                .map(|(thread_state, connection_state)| {
                    thread_state.app_server_client(connection_state)
                }),
            runtime: connection_state.map(|connection_state| connection_state.runtime.clone()),
            thread_source: thread_metadata
                .and_then(|thread_metadata| thread_metadata.thread_source.as_ref())
                .filter(|thread_source| {
                    !matches!(thread_source, ThreadSource::Feature(feature) if feature != "automation")
                })
                .cloned(),
            parent_thread_id: thread_metadata
                .and_then(|thread_metadata| thread_metadata.parent_thread_id.clone()),
        }
    }

    async fn ingest_notification(
        &mut self,
        notification: ServerNotification,
        out: &mut Vec<TrackEventRequest>,
    ) {
        match notification {
            ServerNotification::ThreadArchived(notification) => {
                out.push(TrackEventRequest::ThreadArchive(ThreadArchiveEvent {
                    event_type: "codex_thread_archive_event",
                    event_params: self.thread_archive_event_params(
                        notification.thread_id,
                        ThreadArchiveAction::Archived,
                    ),
                }));
            }
            ServerNotification::ThreadUnarchived(notification) => {
                out.push(TrackEventRequest::ThreadArchive(ThreadArchiveEvent {
                    event_type: "codex_thread_archive_event",
                    event_params: self.thread_archive_event_params(
                        notification.thread_id,
                        ThreadArchiveAction::Unarchived,
                    ),
                }));
            }
            ServerNotification::ItemStarted(notification) => {
                let Some(item_id) = tracked_tool_item_id(&notification.item.payload) else {
                    return;
                };
                let Some(started_at_ms) = option_i64_to_u64(Some(notification.started_at_ms))
                else {
                    return;
                };
                let model_context = match &notification.item.payload {
                    ThreadItemPayload::CommandExecution { model_context, .. } => {
                        model_context.clone()
                    }
                    _ => None,
                };
                self.turn_state(notification.turn_id.clone())
                    .thread_id
                    .get_or_insert(notification.thread_id.clone());
                let key = ToolItemKey {
                    thread_id: notification.thread_id.clone(),
                    turn_id: notification.turn_id.clone(),
                    item_id: item_id.to_string(),
                };
                let cua_identity = cua_mcp_tool_identity(&notification.item.payload);
                if cua_identity.is_some()
                    && self
                        .turns
                        .get(&notification.turn_id)
                        .is_some_and(|turn| turn.completed_cua_tool_item_ids.contains(item_id))
                {
                    return;
                }
                let first_notification = !self.tool_items_started_at_ms.contains_key(&key);
                self.tool_items_started_at_ms
                    .entry(key)
                    .and_modify(|(timestamp, _)| *timestamp = started_at_ms)
                    .or_insert((started_at_ms, model_context));
                if !first_notification {
                    return;
                }
                let Some((server, tool, plugin_id, connector_id)) = cua_identity else {
                    return;
                };
                let Some((connection_state, thread_state, thread_metadata)) = self
                    .thread_context_or_warn(AnalyticsDropSite::cua_tool_call_started(
                        &notification.thread_id,
                        &notification.turn_id,
                        item_id,
                    ))
                else {
                    return;
                };
                let attribution = tool_response_attribution(
                    item_id,
                    /*cell_id*/ None,
                    self.tool_response_states
                        .get(&(notification.thread_id.clone(), notification.turn_id.clone())),
                    self.code_mode_cells.get(&notification.thread_id),
                );
                let turn_metadata = self
                    .turns
                    .get(&notification.turn_id)
                    .and_then(|turn| turn.resolved_config.as_ref())
                    .map(|config| config.turn_metadata.as_ref());
                out.push(TrackEventRequest::CuaToolCallStarted(
                    CodexCuaToolCallStartedEventRequest {
                        event_type: "codex_cua_tool_call_started",
                        event_params: CodexCuaToolCallStartedEventParams {
                            thread_id: notification.thread_id,
                            session_id: thread_metadata.session_id.clone(),
                            turn_id: notification.turn_id,
                            root_turn_id: turn_metadata
                                .and_then(TurnAnalyticsMetadata::root_turn_id),
                            turn_trigger: turn_metadata
                                .and_then(TurnAnalyticsMetadata::turn_trigger),
                            item_id: item_id.to_string(),
                            cell_id: attribution.cell_id,
                            parent_call_id: attribution.parent_call_id,
                            originating_response_id: attribution.originating_response_id,
                            app_server_client: thread_state.app_server_client(connection_state),
                            runtime: connection_state.runtime.clone(),
                            thread_source: thread_metadata.thread_source.clone(),
                            subagent_source: thread_metadata.subagent_source.clone(),
                            parent_thread_id: thread_metadata.parent_thread_id.clone(),
                            tool_event_type: attribution.tool_event_type,
                            started_at_ms,
                            mcp_server_name: server.to_string(),
                            mcp_tool_name: tool.to_string(),
                            plugin_id: plugin_id.map(str::to_string),
                            connector_id: connector_id.map(str::to_string),
                        },
                    },
                ));
            }
            ServerNotification::ItemCompleted(notification) => {
                if matches!(
                    notification.item.payload,
                    ThreadItemPayload::SubAgentActivity { .. }
                ) {
                    let Some(turn_state) = self.turns.get_mut(&notification.turn_id) else {
                        tracing::warn!(
                            thread_id = %notification.thread_id,
                            turn_id = %notification.turn_id,
                            "dropping sub-agent activity tool count update: missing turn state"
                        );
                        return;
                    };
                    turn_state.tool_counts.record(&notification.item.payload);
                    return;
                }
                let Some(item_id) = tracked_tool_item_id(&notification.item.payload) else {
                    return;
                };
                let key = ToolItemKey {
                    thread_id: notification.thread_id.clone(),
                    turn_id: notification.turn_id.clone(),
                    item_id: item_id.to_string(),
                };
                let is_cua = cua_mcp_tool_identity(&notification.item.payload).is_some();
                if is_cua
                    && self
                        .turns
                        .get(&notification.turn_id)
                        .is_some_and(|turn| turn.completed_cua_tool_item_ids.contains(item_id))
                {
                    return;
                }
                let elicitation_type = if matches!(
                    notification.item.payload,
                    ThreadItemPayload::McpToolCall { .. }
                ) {
                    // Producers enqueue known classifications before completion on
                    // the same analytics queue, so completed keys need no history.
                    self.pending_mcp_tool_elicitations
                        .iter()
                        .position(|(pending, _)| pending == &key)
                        .and_then(|index| self.pending_mcp_tool_elicitations.remove(index))
                        .map(|(_, elicitation_type)| elicitation_type)
                } else {
                    None
                };
                let Some(turn_state) = self.turns.get_mut(&notification.turn_id) else {
                    tracing::warn!(
                        thread_id = %notification.thread_id,
                        turn_id = %notification.turn_id,
                        item_id,
                        "dropping turn tool count update: missing turn state"
                    );
                    return;
                };
                turn_state.tool_counts.record(&notification.item.payload);
                let Some((started_at_ms, model_context)) =
                    self.tool_items_started_at_ms.remove(&key)
                else {
                    tracing::warn!(
                        thread_id = %notification.thread_id,
                        turn_id = %notification.turn_id,
                        item_id,
                        "dropping tool item analytics event: missing item started notification"
                    );
                    return;
                };
                let Some(completed_at_ms) = option_i64_to_u64(Some(notification.completed_at_ms))
                else {
                    return;
                };
                let Some((connection_state, thread_state, thread_metadata)) = self
                    .thread_context_or_warn(AnalyticsDropSite::tool_item(&notification, item_id))
                else {
                    return;
                };
                if let Some(mut event) = tool_item_event(ToolItemEventInput {
                    thread_id: &notification.thread_id,
                    turn_id: &notification.turn_id,
                    item: &notification.item.payload,
                    model_context: model_context.as_ref(),
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary: self.item_review_summaries.get(&key),
                    elicitation_type,
                }) {
                    if let TrackEventRequest::McpToolCall(mcp) = &mut event {
                        mcp.event_params.voice_session_id = self
                            .turns
                            .get(&notification.turn_id)
                            .and_then(|turn| turn.voice_session_id.clone());
                    }
                    let turn_metadata = self
                        .turns
                        .get(&notification.turn_id)
                        .and_then(|turn| turn.resolved_config.as_ref())
                        .map(|config| Arc::clone(&config.turn_metadata));
                    // Fast collaborator tools can complete before their sampling response.
                    // Keep the event until that response can supply its originating ID.
                    let emission = if matches!(
                        &notification.item.payload,
                        ThreadItemPayload::CollabAgentToolCall { .. }
                    ) {
                        ToolEventEmission::AwaitResponse
                    } else {
                        ToolEventEmission::ImmediateUnlessCorrelated
                    };
                    self.record_tool_event(
                        &notification.thread_id,
                        &notification.turn_id,
                        turn_metadata.as_deref(),
                        event,
                        emission,
                        out,
                    );
                    if is_cua && let Some(turn) = self.turns.get_mut(&notification.turn_id) {
                        turn.completed_cua_tool_item_ids.insert(item_id.to_string());
                    }
                }
                self.item_review_summaries.remove(&key);
                if self
                    .turns
                    .get(&notification.turn_id)
                    .is_some_and(|turn_state| turn_state.turn_event_emitted)
                    && !self.has_pending_tool_items_for_turn(&notification.turn_id)
                {
                    self.turns.remove(&notification.turn_id);
                }
            }
            ServerNotification::ItemGuardianApprovalReviewStarted(notification) => {
                let _ = notification;
            }
            ServerNotification::ItemGuardianApprovalReviewCompleted(notification) => {
                self.ingest_guardian_review_completed(notification, out);
            }
            ServerNotification::ThreadClosed(notification) => {
                self.tool_response_states.retain(|(thread_id, _), state| {
                    if thread_id == &notification.thread_id {
                        out.extend(state.pending_tool_events.drain(..));
                        false
                    } else {
                        true
                    }
                });
                let closed_turns: Vec<_> = self
                    .turns
                    .iter()
                    .filter(|(_, turn)| turn.thread_id.as_deref() == Some(&notification.thread_id))
                    .map(|(turn_id, _)| turn_id.clone())
                    .collect();
                for turn_id in closed_turns {
                    self.discard_turn(&turn_id);
                }
                self.pending_reviews
                    .retain(|_, review| review.thread_id != notification.thread_id);
                self.code_mode_cells.remove(&notification.thread_id);
                self.pending_mcp_tool_elicitations
                    .retain(|(key, _)| key.thread_id != notification.thread_id);
                if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                    thread.active_voice_session = None;
                    thread.recent_voice_sessions.clear();
                    thread.active_turn_id = None;
                    thread.pending_voice_handoffs.clear();
                }
            }
            ServerNotification::ThreadRealtimeStarted(notification) => {
                self.start_voice_session(
                    notification.thread_id,
                    notification.realtime_session_id,
                    now_unix_seconds(),
                );
            }
            ServerNotification::ThreadRealtimeClosed(notification) => {
                self.close_voice_session(&notification.thread_id, now_unix_seconds());
            }
            ServerNotification::TurnStarted(notification) => {
                let voice_session_id = {
                    let thread = self
                        .threads
                        .entry(notification.thread_id.clone())
                        .or_default();
                    thread.active_turn_id = Some(notification.turn.id.clone());
                    thread
                        .pending_voice_handoffs
                        .pop_front()
                        .unwrap_or_else(|| thread.active_voice_session_id())
                };
                let turn_state = self.turn_state(notification.turn.id);
                turn_state.thread_id = Some(notification.thread_id);
                turn_state.voice_session_id = voice_session_id;
                turn_state.started_at = notification
                    .turn
                    .started_at
                    .and_then(|started_at| u64::try_from(started_at).ok());
            }
            ServerNotification::TurnDiffUpdated(notification) => {
                let turn_state = self.turn_state(notification.turn_id.clone());
                turn_state.thread_id = Some(notification.thread_id);
                turn_state.latest_diff = Some(notification.diff);
            }
            ServerNotification::TurnCompleted(notification) => {
                if let Some(thread) = self.threads.get_mut(&notification.thread_id)
                    && thread.active_turn_id.as_deref() == Some(notification.turn.id.as_str())
                {
                    thread.active_turn_id = None;
                }
                self.flush_pending_tool_events(&notification.thread_id, &notification.turn.id, out);
                let turn_state = self.turn_state(notification.turn.id.clone());
                turn_state.thread_id = Some(notification.thread_id);
                turn_state.completed = Some(CompletedTurnState {
                    status: analytics_turn_status(notification.turn.status),
                    turn_error: notification
                        .turn
                        .error
                        .and_then(|error| error.codex_error_info),
                    completed_at: notification
                        .turn
                        .completed_at
                        .and_then(|completed_at| u64::try_from(completed_at).ok())
                        .unwrap_or_default(),
                    duration_ms: notification
                        .turn
                        .duration_ms
                        .and_then(|duration_ms| u64::try_from(duration_ms).ok()),
                });
                let turn_id = notification.turn.id;
                self.maybe_emit_turn_event(&turn_id, out).await;
            }
            _ => {}
        }
    }

    fn ingest_plugin_measurements(
        &mut self,
        input: PluginMeasurementsInput,
        out: &mut Vec<TrackEventRequest>,
    ) {
        if input.rows.is_empty()
            || input.rows.len() > MAX_PLUGIN_MEASUREMENTS_PER_BATCH
            || !valid_plugin_measurement_identifier(&input.operation)
        {
            return;
        }
        let PluginMeasurementsInput {
            thread_id,
            turn_id,
            item_id,
            originator,
            model_slug,
            reasoning_effort,
            plugin_id,
            execution_id,
            operation,
            rows,
        } = input;
        out.extend(
            rows.into_iter()
                .filter(valid_plugin_measurement_row)
                .map(|row| {
                    TrackEventRequest::PluginMeasurement(CodexPluginMeasurementEventRequest {
                        event_type: "codex_plugin_measurement_event",
                        event_params: CodexPluginMeasurementEventParams {
                            thread_id: thread_id.clone(),
                            turn_id: turn_id.clone(),
                            item_id: item_id.clone(),
                            originator: originator.clone(),
                            model_slug: model_slug.clone(),
                            reasoning_effort: reasoning_effort.clone(),
                            plugin_id: plugin_id.clone(),
                            execution_id: execution_id.clone(),
                            operation: operation.clone(),
                            measurement_name: row.measurement_name,
                            number_value: row.number_value,
                            dimensions: (!row.dimensions.is_empty()).then_some(row.dimensions),
                        },
                    })
                }),
        );
    }

    fn emit_thread_initialized(
        &mut self,
        connection_id: u64,
        thread: codex_app_server_protocol::Thread,
        model: String,
        initialization_mode: ThreadInitializationMode,
        thread_originator: Option<String>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let session_source: SessionSource = thread.source.into();
        let is_worktree = thread.cwd.to_inferred_path_uri().and_then(|cwd| {
            let cwd = cwd.to_abs_path().ok()?;
            codex_git_utils::repository_identity(cwd.as_path())?;
            codex_git_utils::get_git_repo_root(cwd.canonicalize().ok()?.as_path())
                .map(|root| root.join(".git").is_file())
        });
        let session_id = thread.session_id;
        let thread_id = thread.id;
        let parent_thread_id = thread.parent_thread_id;
        let forked_from_thread_id = thread.forked_from_id;
        let Some(connection_state) = self.connections.get(&connection_id) else {
            return;
        };
        let thread_metadata = ThreadMetadataState::from_thread_metadata(
            session_id.clone(),
            &session_source,
            thread.thread_source.map(Into::into),
            parent_thread_id,
            initialization_mode,
        );
        let thread_state = self.threads.entry(thread_id.clone()).or_default();
        if let Some(originator) = thread_originator {
            thread_state.originator = Some(originator);
        }
        thread_state.connection_id = Some(connection_id);
        thread_state.metadata = Some(thread_metadata.clone());
        let app_server_client = thread_state.app_server_client(connection_state);
        out.push(TrackEventRequest::ThreadInitialized(
            ThreadInitializedEvent {
                event_type: "codex_thread_initialized",
                event_params: ThreadInitializedEventParams {
                    thread_id,
                    session_id,
                    app_server_client,
                    runtime: connection_state.runtime.clone(),
                    model,
                    ephemeral: thread.ephemeral,
                    is_worktree,
                    thread_source: thread_metadata.thread_source,
                    initialization_mode,
                    subagent_source: thread_metadata.subagent_source.clone(),
                    parent_thread_id: thread_metadata.parent_thread_id,
                    forked_from_thread_id,
                    created_at: u64::try_from(thread.created_at).unwrap_or_default(),
                },
            },
        ));
        self.flush_pending_mcp_runtime_refreshes(out);
    }

    fn ingest_compaction(&mut self, input: CodexCompactionEvent, out: &mut Vec<TrackEventRequest>) {
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::compaction(&input))
        else {
            return;
        };
        let voice_session_id = thread_state
            .voice_session_id_at(input.started_at)
            .or_else(|| {
                self.turns
                    .get(&input.turn_id)
                    .and_then(|turn| turn.voice_session_id.clone())
            });
        let mut event_params = codex_compaction_event_params(
            input,
            thread_metadata.session_id.clone(),
            thread_state.app_server_client(connection_state),
            connection_state.runtime.clone(),
            thread_metadata.thread_source.clone(),
            thread_metadata.subagent_source.clone(),
            thread_metadata.parent_thread_id.clone(),
        );
        event_params.voice_session_id = voice_session_id;
        out.push(TrackEventRequest::Compaction(Box::new(
            CodexCompactionEventRequest {
                event_type: "codex_compaction_event",
                event_params,
            },
        )));
    }

    fn set_active_voice_session_id(
        &mut self,
        thread_id: String,
        realtime_session_id: Option<String>,
    ) {
        let thread = self.threads.entry(thread_id).or_default();
        let realtime_session_id = realtime_session_id.filter(|id| !id.is_empty());
        let Some(session) = thread.active_voice_session.as_mut() else {
            return;
        };
        session.session_id.clone_from(&realtime_session_id);
        if let Some(turn_id) = thread.active_turn_id.clone() {
            self.turn_state(turn_id).voice_session_id = realtime_session_id;
        }
    }

    fn start_voice_session(
        &mut self,
        thread_id: String,
        realtime_session_id: Option<String>,
        started_at: u64,
    ) {
        self.close_voice_session(&thread_id, started_at);
        let realtime_session_id = realtime_session_id.filter(|id| !id.is_empty());
        let thread = self.threads.entry(thread_id).or_default();
        thread.active_voice_session = Some(VoiceSessionWindow {
            session_id: realtime_session_id.clone(),
            started_at,
            closed_at: None,
        });
        if let Some(turn_id) = thread.active_turn_id.clone() {
            self.turn_state(turn_id).voice_session_id = realtime_session_id;
        }
    }

    fn close_voice_session(&mut self, thread_id: &str, closed_at: u64) {
        let Some(thread) = self.threads.get_mut(thread_id) else {
            return;
        };
        if let Some(mut session) = thread.active_voice_session.take() {
            session.closed_at = Some(closed_at);
            if session.session_id.is_some() {
                if thread.recent_voice_sessions.len() >= MAX_RECENT_VOICE_SESSION_WINDOWS {
                    thread.recent_voice_sessions.pop_front();
                }
                thread.recent_voice_sessions.push_back(session);
            }
        }
    }

    fn ingest_goal(&mut self, input: CodexGoalEvent, out: &mut Vec<TrackEventRequest>) {
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::goal(&input))
        else {
            return;
        };
        out.push(TrackEventRequest::Goal(Box::new(CodexGoalEventRequest {
            event_type: "codex_goal_event",
            event_params: codex_goal_event_params(
                input,
                thread_metadata.session_id.clone(),
                thread_state.app_server_client(connection_state),
                connection_state.runtime.clone(),
                thread_metadata.thread_source.clone(),
                thread_metadata.subagent_source.clone(),
                thread_metadata.parent_thread_id.clone(),
            ),
        })));
    }

    fn ingest_guardian_review_completed(
        &mut self,
        notification: codex_app_server_protocol::ItemGuardianApprovalReviewCompletedNotification,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some((status, resolution)) = guardian_review_result(notification.review.status) else {
            return;
        };
        let (subject_kind, subject_name, trigger) =
            guardian_review_subject_metadata(&notification.action);
        let Some(started_at_ms) = option_i64_to_u64(Some(notification.started_at_ms)) else {
            return;
        };
        let pending_review = PendingReviewState {
            thread_id: notification.thread_id,
            turn_id: notification.turn_id,
            item_id: notification.target_item_id,
            review_id: notification.review_id,
            subject_kind,
            subject_name,
            trigger,
            started_at_ms,
            requested_additional_permissions: guardian_review_requested_additional_permissions(
                &notification.action,
            ),
            requested_network_access: guardian_review_requested_network_access(
                &notification.action,
            ),
        };
        let Some(completed_at_ms) = option_i64_to_u64(Some(notification.completed_at_ms)) else {
            return;
        };
        self.emit_review_event(
            pending_review,
            Reviewer::Guardian,
            status,
            resolution,
            completed_at_ms,
            out,
        );
    }

    fn ingest_turn_steer_response(
        &mut self,
        connection_id: u64,
        request_id: RequestId,
        response: TurnSteerResponse,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some(RequestState::TurnSteer(pending_request)) =
            self.requests.remove(&(connection_id, request_id))
        else {
            return;
        };
        if let Some(turn_state) = self.turns.get_mut(&response.turn_id) {
            turn_state.steer_count += 1;
        }
        self.emit_turn_steer_event(
            connection_id,
            pending_request,
            Some(response.turn_id),
            TurnSteerResult::Accepted,
            /*rejection_reason*/ None,
            out,
        );
    }

    fn emit_turn_steer_event(
        &mut self,
        connection_id: u64,
        pending_request: PendingTurnSteerState,
        accepted_turn_id: Option<String>,
        result: TurnSteerResult,
        rejection_reason: Option<TurnSteerRejectionReason>,
        out: &mut Vec<TrackEventRequest>,
    ) {
        let Some(connection_state) = self.connections.get(&connection_id) else {
            return;
        };
        let drop_site = AnalyticsDropSite::turn_steer(&pending_request.thread_id);
        let Some(thread_state) = self.threads.get(drop_site.thread_id) else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return;
        };
        let Some(thread_metadata) = thread_state.metadata.as_ref() else {
            warn_missing_analytics_context(&drop_site, MissingAnalyticsContext::ThreadMetadata);
            return;
        };
        out.push(TrackEventRequest::TurnSteer(CodexTurnSteerEventRequest {
            event_type: "codex_turn_steer_event",
            event_params: CodexTurnSteerEventParams {
                thread_id: pending_request.thread_id,
                session_id: thread_metadata.session_id.clone(),
                expected_turn_id: Some(pending_request.expected_turn_id),
                accepted_turn_id,
                app_server_client: thread_state.app_server_client(connection_state),
                runtime: connection_state.runtime.clone(),
                thread_source: thread_metadata.thread_source.clone(),
                subagent_source: thread_metadata.subagent_source.clone(),
                parent_thread_id: thread_metadata.parent_thread_id.clone(),
                num_input_images: pending_request.num_input_images,
                result,
                rejection_reason,
                created_at: pending_request.created_at,
            },
        }));
    }

    fn emit_review_event(
        &mut self,
        pending_review: PendingReviewState,
        reviewer: Reviewer,
        status: ReviewStatus,
        resolution: ReviewResolution,
        completed_at_ms: u64,
        out: &mut Vec<TrackEventRequest>,
    ) {
        if let Some(item_key) = item_review_summary_key(&pending_review) {
            self.record_item_review_summary(
                item_key,
                reviewer,
                status,
                resolution,
                &pending_review,
            );
        }
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_or_warn(AnalyticsDropSite::review(&pending_review))
        else {
            return;
        };
        out.push(TrackEventRequest::ReviewEvent(CodexReviewEventRequest {
            event_type: "codex_review_event",
            event_params: CodexReviewEventParams {
                thread_id: pending_review.thread_id,
                turn_id: pending_review.turn_id,
                item_id: pending_review.item_id,
                review_id: pending_review.review_id,
                app_server_client: thread_state.app_server_client(connection_state),
                runtime: connection_state.runtime.clone(),
                thread_source: thread_metadata.thread_source.clone(),
                subagent_source: thread_metadata.subagent_source.clone(),
                parent_thread_id: thread_metadata.parent_thread_id.clone(),
                subject_kind: pending_review.subject_kind,
                subject_name: pending_review.subject_name,
                reviewer,
                trigger: pending_review.trigger,
                status,
                resolution,
                started_at_ms: pending_review.started_at_ms,
                completed_at_ms,
                duration_ms: observed_duration_ms(pending_review.started_at_ms, completed_at_ms),
            },
        }));
    }

    fn record_item_review_summary(
        &mut self,
        item_key: ToolItemKey,
        reviewer: Reviewer,
        status: ReviewStatus,
        resolution: ReviewResolution,
        pending_review: &PendingReviewState,
    ) {
        let summary = self.item_review_summaries.entry(item_key).or_default();
        summary.review_count += 1;
        match reviewer {
            Reviewer::Guardian => summary.guardian_review_count += 1,
            Reviewer::User => summary.user_review_count += 1,
        }
        summary.final_approval_outcome = Some(final_approval_outcome(reviewer, status, resolution));
        summary.requested_additional_permissions |= pending_review.requested_additional_permissions;
        summary.requested_network_access |= pending_review.requested_network_access;
    }

    async fn maybe_emit_turn_event(&mut self, turn_id: &str, out: &mut Vec<TrackEventRequest>) {
        let Some(turn_state) = self.turns.get(turn_id) else {
            return;
        };
        if turn_state.turn_event_emitted {
            return;
        }
        if turn_state.thread_id.is_none()
            || turn_state.num_input_images.is_none()
            || turn_state.resolved_config.is_none()
            || turn_state.profile.is_none()
            || turn_state.completed.is_none()
        {
            return;
        }
        let Some(thread_id) = turn_state.thread_id.as_ref() else {
            return;
        };
        let drop_site = AnalyticsDropSite::turn(thread_id, turn_id);
        let Some((connection_state, thread_state, thread_metadata)) =
            self.context_or_warn(drop_site, turn_state.connection_id)
        else {
            return;
        };
        let turn_event = TrackEventRequest::TurnEvent(Box::new(CodexTurnEventRequest {
            event_type: "codex_turn_event",
            event_params: codex_turn_event_params(
                thread_state.app_server_client(connection_state),
                connection_state.runtime.clone(),
                turn_id.to_string(),
                turn_state,
                thread_metadata,
            ),
        }));
        let accepted_line_event = accepted_line_event_input(turn_id, turn_state);

        out.push(turn_event);
        if let Some((mut input, cwd)) = accepted_line_event {
            input.repo_hash = accepted_line_repo_hash_for_cwd(cwd.as_path()).await;
            out.extend(accepted_line_fingerprint_event_requests(input));
        }
        if self.has_pending_tool_items_for_turn(turn_id) {
            if let Some(turn_state) = self.turns.get_mut(turn_id) {
                turn_state.turn_event_emitted = true;
            }
        } else {
            self.turns.remove(turn_id);
        }
    }

    fn has_pending_tool_items_for_turn(&self, turn_id: &str) -> bool {
        self.tool_items_started_at_ms
            .keys()
            .any(|key| key.turn_id == turn_id)
    }

    /// Resolve the parent connection lazily when a subagent fact arrives first.
    ///
    /// Parents are spawned before their children, so ancestor links cannot cycle.
    fn thread_connection_id(&self, thread_id: &str) -> Option<u64> {
        let mut thread = self.threads.get(thread_id)?;
        while thread.connection_id.is_none() {
            let thread_metadata = thread.metadata.as_ref()?;
            let parent_thread_id = thread_metadata.parent_thread_id.as_deref()?;
            thread = self.threads.get(parent_thread_id)?;
        }
        thread.connection_id
    }

    fn thread_context_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
    ) -> Option<ThreadContext<'_>> {
        self.context_or_warn(drop_site, /*turn_connection_id*/ None)
    }

    fn context_or_warn(
        &self,
        drop_site: AnalyticsDropSite<'_>,
        turn_connection_id: Option<u64>,
    ) -> Option<ThreadContext<'_>> {
        match self.thread_context(drop_site.thread_id, turn_connection_id) {
            Ok(context) => Some(context),
            Err(missing) => {
                warn_missing_analytics_context(&drop_site, missing);
                None
            }
        }
    }

    fn thread_context(
        &self,
        thread_id: &str,
        turn_connection_id: Option<u64>,
    ) -> Result<ThreadContext<'_>, MissingAnalyticsContext> {
        let connection_id = turn_connection_id
            .or_else(|| self.thread_connection_id(thread_id))
            .ok_or(MissingAnalyticsContext::ThreadConnection)?;
        let connection = self
            .connections
            .get(&connection_id)
            .ok_or(MissingAnalyticsContext::Connection { connection_id })?;
        let thread = self
            .threads
            .get(thread_id)
            .ok_or(MissingAnalyticsContext::ThreadMetadata)?;
        let metadata = thread
            .metadata
            .as_ref()
            .ok_or(MissingAnalyticsContext::ThreadMetadata)?;
        Ok((connection, thread, metadata))
    }
}

fn warn_missing_analytics_context(
    drop_site: &AnalyticsDropSite<'_>,
    missing: MissingAnalyticsContext,
) {
    let (missing_context, connection_id) = match missing {
        MissingAnalyticsContext::ThreadConnection => ("thread_connection", None),
        MissingAnalyticsContext::TurnConnection => ("turn_connection", None),
        MissingAnalyticsContext::Connection { connection_id } => {
            ("connection", Some(connection_id))
        }
        MissingAnalyticsContext::ThreadMetadata => ("thread_metadata", None),
    };
    tracing::warn!(
        thread_id = %drop_site.thread_id,
        turn_id = ?drop_site.turn_id,
        review_id = ?drop_site.review_id,
        item_id = ?drop_site.item_id,
        missing_context,
        connection_id,
        "dropping {} analytics event: missing analytics context",
        drop_site.event_name
    );
}

pub(crate) fn tracked_tool_item_id(item: &ThreadItemPayload) -> Option<&str> {
    match item {
        ThreadItemPayload::CommandExecution { id, .. }
        | ThreadItemPayload::FileChange { id, .. }
        | ThreadItemPayload::McpToolCall { id, .. }
        | ThreadItemPayload::DynamicToolCall { id, .. }
        | ThreadItemPayload::CollabAgentToolCall { id, .. } => Some(id),
        ThreadItemPayload::WebSearch(item) => Some(&item.id),
        ThreadItemPayload::ImageGeneration(item) => Some(&item.id),
        ThreadItemPayload::UserMessage { .. }
        | ThreadItemPayload::HookPrompt { .. }
        | ThreadItemPayload::AgentMessage { .. }
        | ThreadItemPayload::FunctionCallOutput { .. }
        | ThreadItemPayload::Plan { .. }
        | ThreadItemPayload::Reasoning { .. }
        | ThreadItemPayload::SubAgentActivity { .. }
        | ThreadItemPayload::ImageView { .. }
        | ThreadItemPayload::Sleep(_)
        | ThreadItemPayload::EnteredReviewMode { .. }
        | ThreadItemPayload::ExitedReviewMode { .. }
        | ThreadItemPayload::ContextCompaction { .. } => None,
    }
}

fn cua_mcp_tool_identity(
    item: &ThreadItemPayload,
) -> Option<(&str, &str, Option<&str>, Option<&str>)> {
    let ThreadItemPayload::McpToolCall {
        server,
        tool,
        plugin_id,
        app_context,
        ..
    } = item
    else {
        return None;
    };
    let connector_id = app_context
        .as_ref()
        .map(|app_context| app_context.connector_id.as_str());
    (tool == "js" && is_node_repl_backed_connector(server, connector_id)).then_some((
        server,
        tool,
        plugin_id.as_deref(),
        connector_id,
    ))
}

fn tool_event_base_mut(event: &mut TrackEventRequest) -> Option<&mut CodexToolItemEventBase> {
    match event {
        TrackEventRequest::CommandExecution(event) => Some(&mut event.event_params.base),
        TrackEventRequest::FileChange(event) => Some(&mut event.event_params.base),
        TrackEventRequest::McpToolCall(event) => Some(&mut event.event_params.base),
        TrackEventRequest::DynamicToolCall(event) => Some(&mut event.event_params.base),
        TrackEventRequest::ControlToolCall(event) => Some(&mut event.event_params.base),
        TrackEventRequest::CollabAgentToolCall(event) => Some(&mut event.event_params.base),
        TrackEventRequest::WebSearch(event) => Some(&mut event.event_params.base),
        TrackEventRequest::ImageGeneration(event) => Some(&mut event.event_params.base),
        _ => None,
    }
}

fn enrich_tool_response_event(
    event: &mut TrackEventRequest,
    state: &ToolResponseState,
    cells: Option<&HashMap<String, CodeModeCellState>>,
) {
    let Some(base) = tool_event_base_mut(event) else {
        return;
    };
    let attribution =
        tool_response_attribution(&base.item_id, base.cell_id.clone(), Some(state), cells);
    base.tool_event_type = attribution.tool_event_type;
    base.cell_id = attribution.cell_id;
    base.parent_call_id = attribution.parent_call_id;
    base.originating_response_id = attribution.originating_response_id;
}

#[derive(Default)]
struct ToolResponseAttribution {
    tool_event_type: Option<ToolEventType>,
    cell_id: Option<String>,
    parent_call_id: Option<String>,
    originating_response_id: Option<String>,
}

fn tool_response_attribution(
    item_id: &str,
    cell_id: Option<String>,
    state: Option<&ToolResponseState>,
    cells: Option<&HashMap<String, CodeModeCellState>>,
) -> ToolResponseAttribution {
    // A cell association can also describe a separately sampled wait call. Classify
    // only from evidence about this exact call ID, not its parent or response lineage.
    let tool_event_type = match (
        state.is_some_and(|state| state.response_ids_by_call_id.contains_key(item_id)),
        state.is_some_and(|state| state.cell_ids_by_child_call_id.contains_key(item_id)),
    ) {
        (true, false) => Some(ToolEventType::ModelToolCall),
        (false, true) => Some(ToolEventType::InnerToolCall),
        (false, false) | (true, true) => None,
    };
    let cell_id = cell_id
        .or_else(|| state.and_then(|state| state.cell_ids_by_child_call_id.get(item_id).cloned()));
    let cell = cell_id.as_ref().and_then(|cell_id| cells?.get(cell_id));
    let parent_call_id =
        cell.and_then(|cell| (cell.parent_call_id != item_id).then(|| cell.parent_call_id.clone()));
    let originating_response_id = state
        .and_then(|state| state.response_ids_by_call_id.get(item_id).cloned())
        .or_else(|| cell.and_then(|cell| cell.originating_response_id.clone()));
    ToolResponseAttribution {
        tool_event_type,
        cell_id: cell.is_some().then_some(cell_id).flatten(),
        parent_call_id,
        originating_response_id,
    }
}

fn item_review_summary_key(pending_review: &PendingReviewState) -> Option<ToolItemKey> {
    match pending_review.subject_kind {
        ReviewSubjectKind::CommandExecution
        | ReviewSubjectKind::FileChange
        | ReviewSubjectKind::McpToolCall => Some(ToolItemKey {
            thread_id: pending_review.thread_id.clone(),
            turn_id: pending_review.turn_id.clone(),
            item_id: pending_review.item_id.clone()?,
        }),
        ReviewSubjectKind::WriteStdin
        | ReviewSubjectKind::Permissions
        | ReviewSubjectKind::NetworkAccess => None,
    }
}

struct ToolItemEventInput<'a> {
    thread_id: &'a str,
    turn_id: &'a str,
    item: &'a ThreadItemPayload,
    model_context: Option<&'a ModelInvocationContext>,
    started_at_ms: u64,
    completed_at_ms: u64,
    connection_state: &'a ConnectionState,
    thread_state: &'a ThreadAnalyticsState,
    thread_metadata: &'a ThreadMetadataState,
    review_summary: Option<&'a ItemReviewSummary>,
    elicitation_type: Option<ElicitationType>,
}

fn tool_item_event(input: ToolItemEventInput<'_>) -> Option<TrackEventRequest> {
    let ToolItemEventInput {
        thread_id,
        turn_id,
        item,
        model_context,
        started_at_ms,
        completed_at_ms,
        connection_state,
        thread_state,
        thread_metadata,
        review_summary,
        elicitation_type,
    } = input;
    match item {
        ThreadItemPayload::CommandExecution {
            id,
            sandbox_type,
            executor_environment_id,
            plugin_id,
            script_path,
            source,
            status,
            command_actions,
            exit_code,
            duration_ms,
            ..
        } => {
            let (terminal_status, failure_kind) = command_execution_outcome(status)?;
            let action_counts = command_action_counts(command_actions);
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                command_execution_tool_name(*source).to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: option_i64_to_u64(*duration_ms),
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::CommandExecution(
                CodexCommandExecutionEventRequest {
                    event_type: "codex_command_execution_event",
                    event_params: CodexCommandExecutionEventParams {
                        executor_environment_id: executor_environment_id.clone(),
                        sandbox_backend: sandbox_type
                            .map(|sandbox| sandbox.as_metric_tag().to_string()),
                        model_slug: model_context.map(|context| context.model_slug.clone()),
                        reasoning_effort: model_context
                            .and_then(|context| context.reasoning_effort.clone()),
                        base,
                        plugin_id: plugin_id.clone(),
                        script_path: safe_plugin_relative_script_path(
                            plugin_id.as_deref(),
                            script_path.as_deref(),
                        ),
                        command_execution_source: *source,
                        exit_code: *exit_code,
                        command_total_action_count: action_counts.total,
                        command_read_action_count: action_counts.read,
                        command_list_files_action_count: action_counts.list_files,
                        command_search_action_count: action_counts.search,
                        command_unknown_action_count: action_counts.unknown,
                    },
                },
            ))
        }
        ThreadItemPayload::FileChange {
            id,
            changes,
            status,
        } => {
            let (terminal_status, failure_kind) = patch_apply_outcome(status)?;
            let counts = file_change_counts(changes);
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                "apply_patch".to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: None,
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::FileChange(CodexFileChangeEventRequest {
                event_type: "codex_file_change_event",
                event_params: CodexFileChangeEventParams {
                    base,
                    file_change_count: usize_to_u64(changes.len()),
                    file_add_count: counts.add,
                    file_update_count: counts.update,
                    file_delete_count: counts.delete,
                    file_move_count: counts.move_,
                },
            }))
        }
        ThreadItemPayload::McpToolCall {
            id,
            server,
            tool,
            status,
            error,
            duration_ms,
            plugin_id,
            app_context,
            ..
        } => {
            let (terminal_status, failure_kind) = mcp_tool_call_outcome(status)?;
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                tool.clone(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: option_i64_to_u64(*duration_ms),
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::McpToolCall(
                CodexMcpToolCallEventRequest {
                    event_type: "codex_mcp_tool_call_event",
                    event_params: CodexMcpToolCallEventParams {
                        base,
                        mcp_server_name: server.clone(),
                        mcp_tool_name: tool.clone(),
                        mcp_error_present: error.is_some(),
                        plugin_id: plugin_id.clone(),
                        connector_id: app_context
                            .as_ref()
                            .map(|app_context| app_context.connector_id.clone()),
                        voice_session_id: None,
                        elicitation_type,
                    },
                },
            ))
        }
        ThreadItemPayload::DynamicToolCall {
            id,
            tool,
            status,
            content_items,
            success,
            duration_ms,
            ..
        } => {
            let (terminal_status, failure_kind) = dynamic_tool_call_outcome(status)?;
            let counts = content_items
                .as_ref()
                .map(|items| dynamic_content_counts(items));
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                tool.clone(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: option_i64_to_u64(*duration_ms),
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::DynamicToolCall(
                CodexDynamicToolCallEventRequest {
                    event_type: "codex_dynamic_tool_call_event",
                    event_params: CodexDynamicToolCallEventParams {
                        base,
                        dynamic_tool_name: tool.clone(),
                        success: *success,
                        output_content_item_count: counts.map(|counts| counts.total),
                        output_text_item_count: counts.map(|counts| counts.text),
                        output_image_item_count: counts.map(|counts| counts.image),
                        output_audio_item_count: counts.map(|counts| counts.audio),
                    },
                },
            ))
        }
        ThreadItemPayload::CollabAgentToolCall {
            id,
            tool,
            status,
            sender_thread_id,
            receiver_thread_ids,
            model,
            reasoning_effort,
            agents_states,
            ..
        } => {
            let (terminal_status, failure_kind) = collab_tool_call_outcome(status)?;
            let base = tool_item_base(
                thread_id,
                turn_id,
                id.clone(),
                collab_agent_tool_name(tool).to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: observed_duration_ms(started_at_ms, completed_at_ms),
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::CollabAgentToolCall(
                CodexCollabAgentToolCallEventRequest {
                    event_type: "codex_collab_agent_tool_call_event",
                    event_params: CodexCollabAgentToolCallEventParams {
                        base,
                        sender_thread_id: sender_thread_id.clone(),
                        receiver_thread_count: usize_to_u64(receiver_thread_ids.len()),
                        receiver_thread_ids: Some(receiver_thread_ids.clone()),
                        requested_model: model.clone(),
                        requested_reasoning_effort: reasoning_effort
                            .as_ref()
                            .and_then(serialize_enum_as_string),
                        agent_state_count: Some(usize_to_u64(agents_states.len())),
                        completed_agent_count: Some(usize_to_u64(
                            agents_states
                                .values()
                                .filter(|state| state.status == CollabAgentStatus::Completed)
                                .count(),
                        )),
                        failed_agent_count: Some(usize_to_u64(
                            agents_states
                                .values()
                                .filter(|state| {
                                    matches!(
                                        state.status,
                                        CollabAgentStatus::Errored
                                            | CollabAgentStatus::Shutdown
                                            | CollabAgentStatus::NotFound
                                    )
                                })
                                .count(),
                        )),
                    },
                },
            ))
        }
        ThreadItemPayload::WebSearch(item) => {
            let base = tool_item_base(
                thread_id,
                turn_id,
                item.id.clone(),
                "web_search".to_string(),
                ToolItemOutcome {
                    terminal_status: ToolItemTerminalStatus::Completed,
                    failure_kind: None,
                    execution_duration_ms: None,
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::WebSearch(CodexWebSearchEventRequest {
                event_type: "codex_web_search_event",
                event_params: CodexWebSearchEventParams {
                    base,
                    web_search_action: item.action.as_ref().map(web_search_action_kind),
                    query_present: !item.query.trim().is_empty(),
                    query_count: web_search_query_count(&item.query, item.action.as_ref()),
                },
            }))
        }
        ThreadItemPayload::ImageGeneration(item) => {
            let (terminal_status, failure_kind) = image_generation_outcome(item.status.as_str());
            let base = tool_item_base(
                thread_id,
                turn_id,
                item.id.clone(),
                "image_generation".to_string(),
                ToolItemOutcome {
                    terminal_status,
                    failure_kind,
                    execution_duration_ms: None,
                },
                ToolItemContext {
                    started_at_ms,
                    completed_at_ms,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary,
                },
            );
            Some(TrackEventRequest::ImageGeneration(
                CodexImageGenerationEventRequest {
                    event_type: "codex_image_generation_event",
                    event_params: CodexImageGenerationEventParams {
                        base,
                        revised_prompt_present: item.revised_prompt.is_some(),
                        saved_path_present: item.saved_path.is_some()
                            || item.saved_path_uri.is_some(),
                        transparent_background: item.transparent_background,
                        imagegen_request_id: item.imagegen_request_id.clone(),
                        generation_id: item.generation_id.clone(),
                    },
                },
            ))
        }
        _ => None,
    }
}

fn safe_plugin_relative_script_path(
    plugin_id: Option<&str>,
    script_path: Option<&str>,
) -> Option<String> {
    let script_path = script_path.filter(|path| is_safe_plugin_relative_path(path))?;
    plugin_id.map(|_| script_path.to_string())
}

struct ToolItemOutcome {
    terminal_status: ToolItemTerminalStatus,
    failure_kind: Option<ToolItemFailureKind>,
    execution_duration_ms: Option<u64>,
}

#[derive(Default)]
struct CommandActionCounts {
    total: u64,
    read: u64,
    list_files: u64,
    search: u64,
    unknown: u64,
}

fn command_action_counts(command_actions: &[CommandAction]) -> CommandActionCounts {
    let mut counts = CommandActionCounts {
        total: usize_to_u64(command_actions.len()),
        ..Default::default()
    };
    for action in command_actions {
        match action {
            CommandAction::Read { .. } => counts.read += 1,
            CommandAction::ListFiles { .. } => counts.list_files += 1,
            CommandAction::Search { .. } => counts.search += 1,
            CommandAction::Unknown { .. } => counts.unknown += 1,
        }
    }
    counts
}

#[derive(Clone, Copy)]
struct ToolItemContext<'a> {
    started_at_ms: u64,
    completed_at_ms: u64,
    connection_state: &'a ConnectionState,
    thread_state: &'a ThreadAnalyticsState,
    thread_metadata: &'a ThreadMetadataState,
    review_summary: Option<&'a ItemReviewSummary>,
}

fn tool_item_base(
    thread_id: &str,
    turn_id: &str,
    item_id: String,
    tool_name: String,
    outcome: ToolItemOutcome,
    context: ToolItemContext<'_>,
) -> CodexToolItemEventBase {
    let thread_metadata = context.thread_metadata;
    let review_summary = context.review_summary.cloned().unwrap_or_default();
    CodexToolItemEventBase {
        thread_id: thread_id.to_string(),
        session_id: thread_metadata.session_id.clone(),
        turn_id: turn_id.to_string(),
        turn_trigger: None,
        root_turn_id: None,
        item_id,
        cell_id: None,
        parent_call_id: None,
        originating_response_id: None,
        subsequent_response_id: None,
        app_server_client: context
            .thread_state
            .app_server_client(context.connection_state),
        runtime: context.connection_state.runtime.clone(),
        thread_source: thread_metadata.thread_source.clone(),
        subagent_source: thread_metadata.subagent_source.clone(),
        parent_thread_id: thread_metadata.parent_thread_id.clone(),
        tool_name,
        tool_event_type: None,
        started_at_ms: context.started_at_ms,
        completed_at_ms: context.completed_at_ms,
        // duration_ms reflects item lifecycle observed by app-server. For web
        // search and image generation in particular, that can be narrower than
        // full upstream execution time.
        duration_ms: observed_duration_ms(context.started_at_ms, context.completed_at_ms),
        execution_duration_ms: outcome.execution_duration_ms,
        review_count: review_summary.review_count,
        guardian_review_count: review_summary.guardian_review_count,
        user_review_count: review_summary.user_review_count,
        final_approval_outcome: review_summary
            .final_approval_outcome
            .unwrap_or(FinalApprovalOutcome::Unknown),
        terminal_status: outcome.terminal_status,
        failure_kind: outcome.failure_kind,
        requested_additional_permissions: review_summary.requested_additional_permissions,
        requested_network_access: review_summary.requested_network_access,
    }
}

fn observed_duration_ms(started_at_ms: u64, completed_at_ms: u64) -> Option<u64> {
    completed_at_ms.checked_sub(started_at_ms)
}

fn user_review_id(request_id: &RequestId) -> String {
    format!("user:{request_id}")
}

fn command_execution_review_result(
    decision: CommandExecutionApprovalDecision,
) -> (ReviewStatus, ReviewResolution) {
    match decision {
        CommandExecutionApprovalDecision::Accept => {
            (ReviewStatus::Approved, ReviewResolution::None)
        }
        CommandExecutionApprovalDecision::AcceptForSession => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
        CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment { .. } => (
            ReviewStatus::Approved,
            ReviewResolution::ExecPolicyAmendment,
        ),
        CommandExecutionApprovalDecision::ApplyNetworkPolicyAmendment {
            network_policy_amendment,
        } => match network_policy_amendment.action {
            NetworkPolicyRuleAction::Allow => (
                ReviewStatus::Approved,
                ReviewResolution::NetworkPolicyAmendment,
            ),
            NetworkPolicyRuleAction::Deny => (
                ReviewStatus::Denied,
                ReviewResolution::NetworkPolicyAmendment,
            ),
        },
        CommandExecutionApprovalDecision::Decline => (ReviewStatus::Denied, ReviewResolution::None),
        CommandExecutionApprovalDecision::Cancel => (ReviewStatus::Aborted, ReviewResolution::None),
    }
}

fn file_change_review_result(
    decision: FileChangeApprovalDecision,
) -> (ReviewStatus, ReviewResolution) {
    match decision {
        FileChangeApprovalDecision::Accept => (ReviewStatus::Approved, ReviewResolution::None),
        FileChangeApprovalDecision::AcceptForSession => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
        FileChangeApprovalDecision::Decline => (ReviewStatus::Denied, ReviewResolution::None),
        FileChangeApprovalDecision::Cancel => (ReviewStatus::Aborted, ReviewResolution::None),
    }
}

fn effective_permissions_review_result(
    response: &CoreRequestPermissionsResponse,
) -> (ReviewStatus, ReviewResolution) {
    if response.permissions.is_empty() {
        return (ReviewStatus::Denied, ReviewResolution::None);
    }

    match response.scope {
        CorePermissionGrantScope::Turn => (ReviewStatus::Approved, ReviewResolution::None),
        CorePermissionGrantScope::Session => {
            (ReviewStatus::Approved, ReviewResolution::SessionApproval)
        }
    }
}

fn guardian_review_result(
    status: GuardianApprovalReviewStatus,
) -> Option<(ReviewStatus, ReviewResolution)> {
    match status {
        GuardianApprovalReviewStatus::InProgress => None,
        GuardianApprovalReviewStatus::Approved => {
            Some((ReviewStatus::Approved, ReviewResolution::None))
        }
        GuardianApprovalReviewStatus::Denied => {
            Some((ReviewStatus::Denied, ReviewResolution::None))
        }
        GuardianApprovalReviewStatus::TimedOut => {
            Some((ReviewStatus::TimedOut, ReviewResolution::None))
        }
        GuardianApprovalReviewStatus::Aborted => {
            Some((ReviewStatus::Aborted, ReviewResolution::None))
        }
    }
}

fn guardian_review_subject_metadata(
    action: &GuardianApprovalReviewAction,
) -> (ReviewSubjectKind, String, ReviewTrigger) {
    match action {
        GuardianApprovalReviewAction::Command { .. } => (
            ReviewSubjectKind::CommandExecution,
            "command_execution".to_string(),
            ReviewTrigger::Initial,
        ),
        GuardianApprovalReviewAction::WriteStdin { .. } => (
            ReviewSubjectKind::WriteStdin,
            "write_stdin".to_string(),
            ReviewTrigger::Initial,
        ),
        GuardianApprovalReviewAction::Execve { .. } => (
            ReviewSubjectKind::CommandExecution,
            "command_execution".to_string(),
            ReviewTrigger::ExecveIntercept,
        ),
        GuardianApprovalReviewAction::ApplyPatch { .. } => (
            ReviewSubjectKind::FileChange,
            "apply_patch".to_string(),
            ReviewTrigger::SandboxDenial,
        ),
        GuardianApprovalReviewAction::NetworkAccess { .. } => (
            ReviewSubjectKind::NetworkAccess,
            "network_access".to_string(),
            ReviewTrigger::NetworkPolicyDenial,
        ),
        GuardianApprovalReviewAction::RequestPermissions { permissions, .. } => {
            let requested_network_access = permissions
                .network
                .as_ref()
                .and_then(|network| network.enabled)
                .unwrap_or(false);
            let trigger = if requested_network_access {
                ReviewTrigger::NetworkPolicyDenial
            } else if permissions.file_system.is_some() {
                ReviewTrigger::SandboxDenial
            } else {
                ReviewTrigger::Initial
            };
            (
                ReviewSubjectKind::Permissions,
                "permissions".to_string(),
                trigger,
            )
        }
        GuardianApprovalReviewAction::McpToolCall { tool_name, .. } => (
            ReviewSubjectKind::McpToolCall,
            tool_name.clone(),
            ReviewTrigger::Initial,
        ),
    }
}

fn guardian_review_requested_additional_permissions(action: &GuardianApprovalReviewAction) -> bool {
    match action {
        GuardianApprovalReviewAction::ApplyPatch { .. }
        | GuardianApprovalReviewAction::NetworkAccess { .. } => true,
        GuardianApprovalReviewAction::RequestPermissions { permissions, .. } => {
            guardian_review_request_permissions_network_enabled(permissions)
                || permissions.file_system.is_some()
        }
        GuardianApprovalReviewAction::Command { .. }
        | GuardianApprovalReviewAction::WriteStdin { .. }
        | GuardianApprovalReviewAction::Execve { .. }
        | GuardianApprovalReviewAction::McpToolCall { .. } => false,
    }
}

fn guardian_review_requested_network_access(action: &GuardianApprovalReviewAction) -> bool {
    match action {
        GuardianApprovalReviewAction::NetworkAccess { .. } => true,
        GuardianApprovalReviewAction::RequestPermissions { permissions, .. } => {
            guardian_review_request_permissions_network_enabled(permissions)
        }
        GuardianApprovalReviewAction::ApplyPatch { .. }
        | GuardianApprovalReviewAction::Command { .. }
        | GuardianApprovalReviewAction::WriteStdin { .. }
        | GuardianApprovalReviewAction::Execve { .. }
        | GuardianApprovalReviewAction::McpToolCall { .. } => false,
    }
}

fn guardian_review_request_permissions_network_enabled(
    permissions: &RequestPermissionProfile,
) -> bool {
    permissions
        .network
        .as_ref()
        .and_then(|network| network.enabled)
        .unwrap_or(false)
}

fn final_approval_outcome(
    reviewer: Reviewer,
    status: ReviewStatus,
    resolution: ReviewResolution,
) -> FinalApprovalOutcome {
    match (reviewer, status, resolution) {
        (Reviewer::Guardian, ReviewStatus::Approved, _) => FinalApprovalOutcome::GuardianApproved,
        (Reviewer::Guardian, ReviewStatus::Denied, _) => FinalApprovalOutcome::GuardianDenied,
        (Reviewer::Guardian, _, _) => FinalApprovalOutcome::GuardianAborted,
        (Reviewer::User, ReviewStatus::Approved, ReviewResolution::SessionApproval) => {
            FinalApprovalOutcome::UserApprovedForSession
        }
        (Reviewer::User, ReviewStatus::Approved, _) => FinalApprovalOutcome::UserApproved,
        (Reviewer::User, ReviewStatus::Denied, _) => FinalApprovalOutcome::UserDenied,
        (Reviewer::User, _, _) => FinalApprovalOutcome::UserAborted,
    }
}

fn command_execution_tool_name(source: CommandExecutionSource) -> &'static str {
    match source {
        CommandExecutionSource::UnifiedExecStartup
        | CommandExecutionSource::UnifiedExecInteraction => "unified_exec",
        CommandExecutionSource::UserShell => "user_shell",
        CommandExecutionSource::Agent => "shell",
    }
}

fn command_execution_outcome(
    status: &CommandExecutionStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        CommandExecutionStatus::InProgress => None,
        CommandExecutionStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        CommandExecutionStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
        CommandExecutionStatus::Declined => Some((
            ToolItemTerminalStatus::Rejected,
            Some(ToolItemFailureKind::ApprovalDenied),
        )),
    }
}

fn patch_apply_outcome(
    status: &PatchApplyStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        PatchApplyStatus::InProgress => None,
        PatchApplyStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        PatchApplyStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
        PatchApplyStatus::Declined => Some((
            ToolItemTerminalStatus::Rejected,
            Some(ToolItemFailureKind::ApprovalDenied),
        )),
    }
}

fn mcp_tool_call_outcome(
    status: &McpToolCallStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        McpToolCallStatus::InProgress => None,
        McpToolCallStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        McpToolCallStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
    }
}

fn dynamic_tool_call_outcome(
    status: &DynamicToolCallStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        DynamicToolCallStatus::InProgress => None,
        DynamicToolCallStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        DynamicToolCallStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
    }
}

fn collab_tool_call_outcome(
    status: &CollabAgentToolCallStatus,
) -> Option<(ToolItemTerminalStatus, Option<ToolItemFailureKind>)> {
    match status {
        CollabAgentToolCallStatus::InProgress => None,
        CollabAgentToolCallStatus::Completed => Some((ToolItemTerminalStatus::Completed, None)),
        CollabAgentToolCallStatus::Interrupted => Some((ToolItemTerminalStatus::Interrupted, None)),
        CollabAgentToolCallStatus::Failed => Some((
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        )),
    }
}

fn image_generation_outcome(status: &str) -> (ToolItemTerminalStatus, Option<ToolItemFailureKind>) {
    match status {
        "failed" | "error" => (
            ToolItemTerminalStatus::Failed,
            Some(ToolItemFailureKind::ToolError),
        ),
        _ => (ToolItemTerminalStatus::Completed, None),
    }
}

fn collab_agent_tool_name(tool: &CollabAgentTool) -> &'static str {
    match tool {
        CollabAgentTool::SpawnAgent => "spawn_agent",
        CollabAgentTool::SendInput => "send_input",
        CollabAgentTool::ResumeAgent => "resume_agent",
        CollabAgentTool::Wait => "wait_agent",
        CollabAgentTool::CloseAgent => "close_agent",
        CollabAgentTool::SendMessage => "send_message",
        CollabAgentTool::FollowupTask => "followup_task",
        CollabAgentTool::InterruptAgent => "interrupt_agent",
        CollabAgentTool::ListAgents => "list_agents",
    }
}

#[derive(Default)]
struct FileChangeCounts {
    add: u64,
    update: u64,
    delete: u64,
    move_: u64,
}

fn file_change_counts(changes: &[codex_app_server_protocol::FileUpdateChange]) -> FileChangeCounts {
    let mut counts = FileChangeCounts::default();
    for change in changes {
        match &change.kind {
            PatchChangeKind::Add => counts.add += 1,
            PatchChangeKind::Delete => counts.delete += 1,
            PatchChangeKind::Update {
                move_path: Some(_), ..
            } => counts.move_ += 1,
            PatchChangeKind::Update {
                move_path: None, ..
            } => counts.update += 1,
        }
    }
    counts
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DynamicContentCounts {
    total: u64,
    text: u64,
    image: u64,
    audio: u64,
}

fn dynamic_content_counts(items: &[DynamicToolCallOutputContentItem]) -> DynamicContentCounts {
    let mut text = 0;
    let mut image = 0;
    let mut audio = 0;
    for item in items {
        match item {
            DynamicToolCallOutputContentItem::InputText { .. } => text += 1,
            DynamicToolCallOutputContentItem::InputImage { .. } => image += 1,
            DynamicToolCallOutputContentItem::InputAudio { .. } => audio += 1,
        }
    }
    DynamicContentCounts {
        total: usize_to_u64(items.len()),
        text,
        image,
        audio,
    }
}

fn web_search_action_kind(action: &WebSearchAction) -> WebSearchActionKind {
    match action {
        WebSearchAction::Search { .. } => WebSearchActionKind::Search,
        WebSearchAction::OpenPage { .. } => WebSearchActionKind::OpenPage,
        WebSearchAction::FindInPage { .. } => WebSearchActionKind::FindInPage,
        WebSearchAction::Other => WebSearchActionKind::Other,
    }
}

fn web_search_query_count(query: &str, action: Option<&WebSearchAction>) -> Option<u64> {
    match action {
        Some(WebSearchAction::Search { query, queries }) => queries
            .as_ref()
            .map(|queries| usize_to_u64(queries.len()))
            .or_else(|| query.as_ref().map(|_| 1)),
        Some(WebSearchAction::OpenPage { .. })
        | Some(WebSearchAction::FindInPage { .. })
        | Some(WebSearchAction::Other) => None,
        None => (!query.trim().is_empty()).then_some(1),
    }
}

fn accepted_line_event_input(
    turn_id: &str,
    turn_state: &TurnState,
) -> Option<(AcceptedLineFingerprintEventInput, PathBuf)> {
    let latest_diff = turn_state.latest_diff.as_deref()?;
    let summary = accepted_line_counts_from_unified_diff(latest_diff);
    if summary.accepted_added_lines == 0 && summary.accepted_deleted_lines == 0 {
        return None;
    }

    let thread_id = turn_state.thread_id.clone()?;
    let resolved_config = turn_state.resolved_config.clone()?;

    Some((
        AcceptedLineFingerprintEventInput {
            event_type: "codex.accepted_line_fingerprints",
            turn_id: turn_id.to_string(),
            thread_id,
            product_surface: Some("codex".to_string()),
            model_slug: Some(resolved_config.model.clone()),
            completed_at: now_unix_seconds(),
            repo_hash: None,
            accepted_added_lines: summary.accepted_added_lines,
            accepted_deleted_lines: summary.accepted_deleted_lines,
        },
        resolved_config.permission_profile_cwd,
    ))
}

fn codex_turn_event_params(
    app_server_client: CodexAppServerClientMetadata,
    runtime: CodexRuntimeMetadata,
    turn_id: String,
    turn_state: &TurnState,
    thread_metadata: &ThreadMetadataState,
) -> CodexTurnEventParams {
    let (
        Some(thread_id),
        Some(num_input_images),
        Some(resolved_config),
        Some(profile),
        Some(completed),
    ) = (
        turn_state.thread_id.clone(),
        turn_state.num_input_images,
        turn_state.resolved_config.clone(),
        turn_state.profile.clone(),
        turn_state.completed.clone(),
    )
    else {
        unreachable!("turn event params require a fully populated turn state");
    };
    let started_at = turn_state.started_at;
    let TurnResolvedConfigFact {
        turn_id: _resolved_turn_id,
        thread_id: _resolved_thread_id,
        turn_metadata,
        active_plugin_ids_at_turn_start,
        num_input_images: _resolved_num_input_images,
        submission_type,
        ephemeral,
        session_source: _session_source,
        model,
        model_provider,
        permission_profile,
        permission_profile_cwd,
        reasoning_effort,
        reasoning_summary,
        service_tier,
        approval_policy,
        approvals_reviewer,
        guardian_v2_enabled,
        multi_agent_version,
        sandbox_network_access,
        windows_mxc_opt_out,
        collaboration_mode,
        personality,
        workspace_kind,
        is_first_turn,
    } = resolved_config;
    let TurnProfile {
        critical_path,
        before_first_sampling_ms,
        sampling_ms,
        compaction_ms,
        between_sampling_overhead_ms,
        tool_blocking_ms,
        after_last_sampling_ms,
        sampling_request_count,
        sampling_retry_count,
        tools_change_count,
    } = profile;
    let token_usage = turn_state.token_usage.clone();
    let codex_error = turn_state.codex_error.as_ref();
    let codex_error_subreason = match (
        completed.status,
        &completed.turn_error,
        codex_error.and_then(|error| error.subreason),
    ) {
        (
            Some(TurnStatus::Failed),
            Some(CodexErrorInfo::HttpConnectionFailed {
                http_status_code: Some(403),
            }),
            Some(reason @ CodexErrorSubreason::RequestAuthorizationDenied),
        )
        | (
            Some(TurnStatus::Failed),
            Some(CodexErrorInfo::ModelNotFound),
            Some(reason @ CodexErrorSubreason::ModelNotInAccessibleCatalog),
        )
        | (
            Some(TurnStatus::Failed),
            Some(CodexErrorInfo::Other),
            Some(reason @ CodexErrorSubreason::UnsupportedValue),
        )
        | (
            Some(TurnStatus::Failed),
            Some(CodexErrorInfo::ResponseTooManyFailedAttempts {
                http_status_code: Some(429),
            }),
            Some(reason @ CodexErrorSubreason::RouteRateLimitExceeded),
        ) => Some(reason),
        _ => None,
    };
    CodexTurnEventParams {
        critical_path: critical_path.into(),
        thread_id,
        session_id: thread_metadata.session_id.clone(),
        turn_id,
        active_plugin_ids_at_turn_start,
        voice_session_id: turn_state.voice_session_id.clone(),
        root_turn_id: turn_metadata.root_turn_id(),
        turn_trigger: turn_metadata.turn_trigger(),
        codex_turn_source: turn_metadata.codex_turn_source(),
        app_server_client,
        runtime,
        submission_type,
        ephemeral,
        thread_source: thread_metadata.thread_source.clone(),
        initialization_mode: thread_metadata.initialization_mode,
        subagent_source: thread_metadata.subagent_source.clone(),
        parent_thread_id: thread_metadata.parent_thread_id.clone(),
        model: Some(model),
        model_provider,
        sandbox_policy: Some(sandbox_policy_mode(
            &permission_profile,
            permission_profile_cwd.as_path(),
        )),
        reasoning_effort: reasoning_effort.map(|value| value.to_string()),
        reasoning_summary: reasoning_summary_mode(reasoning_summary),
        service_tier: service_tier
            .map(|value| value.to_string())
            .unwrap_or_else(|| "default".to_string()),
        approval_policy: approval_policy.to_string(),
        granular_approval_config: match approval_policy {
            AskForApproval::Granular(config) => Some(config),
            AskForApproval::UnlessTrusted | AskForApproval::OnRequest | AskForApproval::Never => {
                None
            }
        },
        approvals_reviewer: approvals_reviewer.to_string(),
        guardian_v2_enabled,
        multi_agent_version,
        sandbox_network_access,
        windows_mxc_opt_out,
        collaboration_mode: Some(collaboration_mode_mode(collaboration_mode)),
        personality: personality_mode(personality),
        workspace_kind,
        num_input_images,
        image_preparations: turn_state.image_preparations.clone(),
        is_first_turn,
        status: completed.status,
        explicit_client_interrupt_requested_at_ms: turn_state
            .explicit_client_interrupt_requested_at_ms,
        turn_error: completed.turn_error,
        codex_error_kind: codex_error.map(|error| error.kind),
        codex_error_subreason,
        codex_error_http_status_code: codex_error.and_then(|error| error.http_status_code),
        usage_limit_window_minutes: codex_error.and_then(|error| error.usage_limit_window_minutes),
        steer_count: Some(turn_state.steer_count),
        used_dictation: match turn_state.dictation {
            TurnDictation::Known(value) => Some(value),
            TurnDictation::NoUserInput | TurnDictation::Unknown => None,
        },
        total_tool_call_count: Some(turn_state.tool_counts.total),
        shell_command_count: Some(turn_state.tool_counts.shell_command),
        file_change_count: Some(turn_state.tool_counts.file_change),
        mcp_tool_call_count: Some(turn_state.tool_counts.mcp_tool_call),
        dynamic_tool_call_count: Some(turn_state.tool_counts.dynamic_tool_call),
        subagent_tool_call_count: Some(turn_state.tool_counts.subagent_tool_call),
        web_search_count: Some(turn_state.tool_counts.web_search),
        image_generation_count: Some(turn_state.tool_counts.image_generation),
        input_tokens: token_usage
            .as_ref()
            .map(|token_usage| token_usage.input_tokens),
        cached_input_tokens: token_usage
            .as_ref()
            .map(|token_usage| token_usage.cached_input_tokens),
        cache_write_input_tokens: token_usage
            .as_ref()
            .map(|token_usage| token_usage.cache_write_input_tokens),
        output_tokens: token_usage
            .as_ref()
            .map(|token_usage| token_usage.output_tokens),
        reasoning_output_tokens: token_usage
            .as_ref()
            .map(|token_usage| token_usage.reasoning_output_tokens),
        total_tokens: token_usage
            .as_ref()
            .map(|token_usage| token_usage.total_tokens),
        before_first_sampling_ms,
        sampling_ms,
        compaction_ms,
        between_sampling_overhead_ms,
        tool_blocking_ms,
        after_last_sampling_ms,
        sampling_request_count,
        sampling_retry_count,
        tools_change_count,
        duration_ms: completed.duration_ms,
        started_at,
        completed_at: Some(completed.completed_at),
    }
}

fn sandbox_policy_mode(permission_profile: &PermissionProfile, cwd: &Path) -> &'static str {
    match permission_profile {
        PermissionProfile::Disabled => "full_access",
        PermissionProfile::External { .. } => "external_sandbox",
        PermissionProfile::Managed { .. } => {
            let file_system_policy = permission_profile.file_system_sandbox_policy();
            if file_system_policy.has_full_disk_write_access() {
                if permission_profile.network_sandbox_policy().is_enabled() {
                    "full_access"
                } else {
                    "external_sandbox"
                }
            } else if file_system_policy
                .get_writable_roots_with_cwd(cwd)
                .is_empty()
            {
                "read_only"
            } else {
                "workspace_write"
            }
        }
    }
}

fn collaboration_mode_mode(mode: ModeKind) -> &'static str {
    match mode {
        ModeKind::Plan => "plan",
        ModeKind::Default => "default",
    }
}

fn reasoning_summary_mode(summary: Option<ReasoningSummary>) -> Option<String> {
    match summary {
        Some(ReasoningSummary::None) | None => None,
        Some(summary) => Some(summary.to_string()),
    }
}

fn personality_mode(personality: Option<Personality>) -> Option<String> {
    match personality {
        Some(Personality::None) | None => None,
        Some(personality) => Some(personality.to_string()),
    }
}

fn analytics_turn_status(status: codex_app_server_protocol::TurnStatus) -> Option<TurnStatus> {
    match status {
        codex_app_server_protocol::TurnStatus::Completed => Some(TurnStatus::Completed),
        codex_app_server_protocol::TurnStatus::Failed => Some(TurnStatus::Failed),
        codex_app_server_protocol::TurnStatus::Interrupted => Some(TurnStatus::Interrupted),
        codex_app_server_protocol::TurnStatus::InProgress => None,
    }
}

fn num_input_images(input: &[UserInput]) -> usize {
    input
        .iter()
        .filter(|item| matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. }))
        .count()
}

fn rejection_reason_from_error_type(
    error_type: Option<AnalyticsJsonRpcError>,
) -> Option<TurnSteerRejectionReason> {
    match error_type? {
        AnalyticsJsonRpcError::TurnSteer(error) => Some(error.into()),
        AnalyticsJsonRpcError::Input(error) => Some(error.into()),
    }
}

pub(crate) fn skill_id_for_local_skill(
    repo_url: Option<&str>,
    repo_root: Option<&Path>,
    skill_path: &PathUri,
    skill_name: &str,
) -> String {
    let path = normalize_path_for_skill_id(repo_url, repo_root, skill_path);
    let prefix = if let Some(url) = repo_url {
        format!("repo_{url}")
    } else {
        "personal".to_string()
    };
    let raw_id = format!("{prefix}_{path}_{skill_name}");
    let mut hasher = sha1::Sha1::new();
    sha1::Digest::update(&mut hasher, raw_id.as_bytes());
    format!("{:x}", sha1::Digest::finalize(hasher))
}

/// Returns a normalized path for skill ID construction.
///
/// - Repo-scoped skills use a path relative to the repo root.
/// - User/admin/system skills use an absolute path.
pub(crate) fn normalize_path_for_skill_id(
    repo_url: Option<&str>,
    repo_root: Option<&Path>,
    skill_path: &PathUri,
) -> String {
    // Foreign paths have no host repository to inspect; retain their native spelling for telemetry.
    let Ok(skill_path) = skill_path.to_abs_path() else {
        return skill_path.inferred_native_path_string().replace('\\', "/");
    };
    let resolved_path =
        std::fs::canonicalize(skill_path.as_path()).unwrap_or_else(|_| skill_path.to_path_buf());
    match (repo_url, repo_root) {
        (Some(_), Some(root)) => {
            let resolved_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            resolved_path
                .strip_prefix(&resolved_root)
                .unwrap_or(resolved_path.as_path())
                .to_string_lossy()
                .replace('\\', "/")
        }
        _ => resolved_path.to_string_lossy().replace('\\', "/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_app_server_protocol::JSONRPCErrorError;
    use codex_app_server_protocol::ThreadClosedNotification;
    use codex_protocol::models::SandboxEnforcement;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;

    #[tokio::test]
    async fn pending_classifications_evict_oldest_and_clean_up() {
        let mut reducer = AnalyticsReducer::default();
        let mut events = Vec::new();
        let keys = (0..=MAX_TOOL_RESPONSE_ENTRIES)
            .map(|index| ToolItemKey {
                thread_id: if index == MAX_TOOL_RESPONSE_ENTRIES {
                    "other-thread"
                } else {
                    "thread"
                }
                .to_string(),
                turn_id: "turn".to_string(),
                item_id: index.to_string(),
            })
            .collect::<Vec<_>>();
        let assert_pending = |reducer: &AnalyticsReducer, keys: &[ToolItemKey]| {
            let expected = keys
                .iter()
                .cloned()
                .map(|key| (key, ElicitationType::AuthOrLink))
                .collect::<VecDeque<_>>();
            assert!(reducer.pending_mcp_tool_elicitations == expected);
        };
        for key in &keys {
            reducer
                .ingest(
                    AnalyticsFact::Custom(CustomAnalyticsFact::McpToolCallElicitation(
                        McpToolCallElicitation {
                            thread_id: key.thread_id.clone(),
                            turn_id: key.turn_id.clone(),
                            item_id: key.item_id.clone(),
                            elicitation_type: ElicitationType::AuthOrLink,
                        },
                    )),
                    &mut events,
                )
                .await;
        }
        assert_pending(&reducer, &keys[1..]);

        // A duplicate at capacity keeps the first value and original arrival order.
        reducer
            .ingest(
                AnalyticsFact::Custom(CustomAnalyticsFact::McpToolCallElicitation(
                    McpToolCallElicitation {
                        thread_id: keys[1].thread_id.clone(),
                        turn_id: keys[1].turn_id.clone(),
                        item_id: keys[1].item_id.clone(),
                        elicitation_type: ElicitationType::Approval,
                    },
                )),
                &mut events,
            )
            .await;
        assert_pending(&reducer, &keys[1..]);

        // Out-of-order completion consumes its marker even without turn context.
        reducer
            .ingest(
                AnalyticsFact::Notification(Box::new(ServerNotification::ItemCompleted(
                    ItemCompletedNotification::new(
                        keys[2].thread_id.clone(),
                        keys[2].turn_id.clone(),
                        ThreadItemPayload::McpToolCall {
                            id: keys[2].item_id.clone(),
                            server: "server".to_string(),
                            environment_id: None,
                            tool: "tool".to_string(),
                            status: McpToolCallStatus::Failed,
                            arguments: serde_json::json!({}),
                            app_context: None,
                            mcp_app_resource_uri: None,
                            mcp_app_ui: None,
                            plugin_id: None,
                            read_only_hint: None,
                            result: None,
                            error: None,
                            duration_ms: None,
                        },
                        /*started_at_ms*/ None,
                        /*completed_at_ms*/ 1_000,
                    ),
                ))),
                &mut events,
            )
            .await;
        let mut remaining = keys[1..].to_vec();
        remaining.remove(1);
        assert_pending(&reducer, &remaining);

        reducer
            .ingest(
                AnalyticsFact::Notification(Box::new(ServerNotification::ThreadClosed(
                    ThreadClosedNotification {
                        thread_id: "thread".to_string(),
                    },
                ))),
                &mut events,
            )
            .await;
        assert_pending(&reducer, &keys[MAX_TOOL_RESPONSE_ENTRIES..]);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn rejected_turn_interrupt_removes_pending_analytics_request() {
        let mut reducer = AnalyticsReducer::default();
        let mut out = Vec::new();
        let connection_id = 7;
        let request_id = RequestId::Integer(4);
        let request_key = (connection_id, request_id.clone());

        reducer
            .ingest(
                AnalyticsFact::ExplicitClientInterruptRequest {
                    connection_id,
                    request_id: request_id.clone(),
                    turn_id: "turn-2".to_string(),
                    requested_at_ms: 1716000000123,
                },
                &mut out,
            )
            .await;

        assert!(reducer.requests.contains_key(&request_key));

        reducer
            .ingest(
                AnalyticsFact::ErrorResponse {
                    connection_id,
                    request_id,
                    error: JSONRPCErrorError {
                        code: -32600,
                        message: "no active turn to interrupt".to_string(),
                        data: None,
                    },
                    error_type: None,
                },
                &mut out,
            )
            .await;

        assert!(!reducer.requests.contains_key(&request_key));
        assert!(out.is_empty());
    }

    #[test]
    fn managed_full_disk_with_restricted_network_reports_external_sandbox() {
        let permission_profile = PermissionProfile::from_runtime_permissions_with_enforcement(
            SandboxEnforcement::Managed,
            &FileSystemSandboxPolicy::unrestricted(),
            NetworkSandboxPolicy::Restricted,
        );

        assert_eq!(
            sandbox_policy_mode(&permission_profile, Path::new("/")),
            "external_sandbox"
        );
    }

    #[test]
    fn guardian_review_result_maps_terminal_statuses() {
        assert!(guardian_review_result(GuardianApprovalReviewStatus::InProgress).is_none());
        assert!(matches!(
            guardian_review_result(GuardianApprovalReviewStatus::TimedOut),
            Some((ReviewStatus::TimedOut, ReviewResolution::None))
        ));
    }

    #[test]
    fn dynamic_content_counts_include_audio() {
        let items = vec![
            DynamicToolCallOutputContentItem::InputText {
                text: "ok".to_string(),
            },
            DynamicToolCallOutputContentItem::InputImage {
                image_url: Arc::from("data:image/png;base64,AAA"),
            },
            DynamicToolCallOutputContentItem::InputAudio {
                audio_url: "data:audio/wav;base64,YXVkaW8=".to_string(),
            },
        ];

        assert_eq!(
            dynamic_content_counts(&items),
            DynamicContentCounts {
                total: 3,
                text: 1,
                image: 1,
                audio: 1,
            }
        );
    }

    #[test]
    fn command_execution_script_paths_reject_unsafe_values() {
        assert_eq!(
            safe_plugin_relative_script_path(
                Some("sample@openai-curated"),
                Some("/home/user/.codex/plugins/cache/openai-curated/sample/scripts/run.py"),
            ),
            None
        );
        assert_eq!(
            safe_plugin_relative_script_path(Some("sample@openai-curated"), Some("scripts/run.py"),),
            Some("scripts/run.py".to_string())
        );
        assert_eq!(
            safe_plugin_relative_script_path(/*plugin_id*/ None, Some("scripts/run.py"),),
            None
        );
    }
}
