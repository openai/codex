//! Session- and turn-scoped helpers for talking to model provider APIs.
//!
//! `ModelClient` is intended to live for the lifetime of a Codex session and holds the stable
//! configuration and state needed to talk to a provider (auth, provider selection, conversation id,
//! and transport fallback state).
//!
//! Per-turn settings (model selection, reasoning controls, telemetry context, and turn metadata)
//! are passed explicitly to streaming and unary methods so that the turn lifetime is visible at the
//! call site.
//!
//! A [`ModelClientSession`] is created per turn and is used to stream one or more Responses API
//! requests during that turn. It reuses the Responses HTTP pool or WebSocket connection and
//! stores per-turn state such as the `x-codex-turn-state` token used for sticky routing.
//! Cached connections, incremental response state, and turn routing are discarded when auth
//! ownership changes.
//!
//! WebSocket prewarm is a v2-only `response.create` with `generate=false`; it waits for completion
//! so the next request can reuse the same connection and `previous_response_id`.
//!
//! Turn execution performs prewarm as a best-effort step before the first stream request so the
//! subsequent request can reuse the same connection.
//!
//! ## Retry-Budget Tradeoff
//!
//! WebSocket prewarm is treated as the first websocket connection attempt for a turn. If it
//! fails, normal stream retry/fallback logic handles recovery on the same turn.

use codex_login::AuthOwner;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;

mod http_transport;
mod response_delivery;
#[path = "client_tool_metadata.rs"]
mod tool_metadata;

pub(crate) use http_transport::ResponsesTurnState;
use http_transport::TransportPreparation;
use response_delivery::ResponseDelivery;

use crate::CodexResponsesHeaders;
use crate::PromptCacheKey;
use crate::UsageAttributionPolicy;
use crate::tools::ExecutedToolCalls;
use async_channel::Sender;
use codex_api::AgentIdentityTelemetry;
use codex_api::ApiError;
use codex_api::AuthProvider;
use codex_api::Compression;
use codex_api::MemoriesClient as ApiMemoriesClient;
use codex_api::MemorySummarizeInput as ApiMemorySummarizeInput;
use codex_api::MemorySummarizeOutput as ApiMemorySummarizeOutput;
use codex_api::Provider as ApiProvider;
use codex_api::RESPONSES_PATH;
use codex_api::RawMemory as ApiRawMemory;
use codex_api::RealtimeCallClient as ApiRealtimeCallClient;
use codex_api::RealtimeSessionConfig as ApiRealtimeSessionConfig;
use codex_api::Reasoning;
use codex_api::ReasoningContext;
use codex_api::RequestTelemetry;
use codex_api::ResponseCreateWsRequest;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesClient as ApiResponsesClient;
use codex_api::ResponsesOptions as ApiResponsesOptions;
use codex_api::ResponsesWebsocketClient as ApiWebSocketResponsesClient;
use codex_api::ResponsesWebsocketConnection as ApiWebSocketConnection;
use codex_api::ResponsesWsRequest;
use codex_api::SharedAuthProvider;
use codex_api::SseTelemetry;
use codex_api::StreamOptions;
use codex_api::TransportError;
use codex_api::WebsocketTelemetry;
pub use codex_api::X_CODEX_TURN_METADATA_HEADER;
use codex_api::auth_header_telemetry;
use codex_api::build_session_headers;
use codex_api::create_text_param_for_request;
use codex_api::response_create_client_metadata;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::RefreshTokenError;
use codex_login::UnauthorizedRecovery;
use codex_login::default_client::add_originator_header;
use codex_otel::SessionTelemetry;
use codex_otel::WEBSOCKET_CONTINUATION_COUNT_METRIC;
use codex_otel::current_span_w3c_trace_context;
use codex_otel::inject_span_w3c_trace_headers;
use codex_protocol::ResponseItemId;
use codex_protocol::auth::AuthMode;

use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::ToolResultBody;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::AuthRecoveryEvent;
use codex_protocol::protocol::Event as ProtocolEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::W3cTraceContext;
use codex_rollout_trace::InferenceTraceAttempt;
use codex_rollout_trace::InferenceTraceContext;
use codex_tools::ToolSpec;
use codex_tools::create_tools_json_for_responses_lite;
use codex_tools::create_tools_raw_json_for_responses_api;
use eventsource_stream::Event;
use eventsource_stream::EventStreamError;
use futures::StreamExt;
use http::HeaderMap as ApiHeaderMap;
use http::HeaderValue;
use http::StatusCode;
use serde::Deserialize;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tracing::instrument;
use tracing::trace;
use tracing::warn;

use crate::attestation::AttestationContext;
use crate::attestation::AttestationProvider;
use crate::attestation::X_OAI_ATTESTATION_HEADER;
use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::client_common::ResponseStream;
use crate::client_common::SamplingStream;
use crate::client_common::service_tier_for_request;
use crate::context::BaseInstructionsFragment;
use crate::context::ContextualUserFragment;
use crate::cyber_access_program;
use crate::feedback_tags;
use crate::responses_metadata::CLIENT_SESSION_VIRTUAL_HEADER;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_metadata::subagent_header_value;
use crate::session::cyber_fallback;
use crate::session::turn_context::TurnContext;
use crate::util::emit_feedback_auth_recovery_tags;
use codex_feedback::FeedbackRequestTags;
use codex_feedback::emit_feedback_request_tags_with_auth_env;
use codex_login::auth::AgentIdentityAuthPolicy;
use codex_login::auth_env_telemetry::AuthEnvTelemetry;
use codex_login::auth_env_telemetry::collect_auth_env_telemetry;
use codex_model_provider::AgentIdentitySessionFallback;
use codex_model_provider::ProviderAuthScope;
use codex_model_provider::ProviderUnauthorizedRecovery;
use codex_model_provider::ResolvedProviderRequest as CurrentClientSetup;
use codex_model_provider::ResponsesConnectionKey;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::WorkspaceRoutingContext;
#[cfg(test)]
use codex_model_provider_info::DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_NAME;
use codex_model_provider_info::WireApi;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrKind;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use codex_response_debug_context::extract_response_debug_context;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use codex_response_debug_context::telemetry_api_error_message;
use codex_response_debug_context::telemetry_transport_error_message;
use codex_thread_context_ids::ThreadContextIds;

pub const OPENAI_BETA_HEADER: &str = "OpenAI-Beta";
pub const X_CODEX_INSTALLATION_ID_HEADER: &str = "x-codex-installation-id";
pub const X_CODEX_ROUTING_HINT_HEADER: &str = "x-codex-routing-hint";
pub const X_CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
pub const X_CODEX_PARENT_THREAD_ID_HEADER: &str = "x-codex-parent-thread-id";
pub const X_CODEX_WINDOW_ID_HEADER: &str = "x-codex-window-id";
pub const X_OPENAI_MEMGEN_REQUEST_HEADER: &str = "x-openai-memgen-request";
pub const X_OPENAI_SUBAGENT_HEADER: &str = "x-openai-subagent";
pub const X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER: &str =
    "x-responsesapi-include-timing-metrics";
const X_CODEX_WS_STREAM_REQUEST_START_MS_CLIENT_METADATA_KEY: &str =
    "x-codex-ws-stream-request-start-ms";
const WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";
const RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE: &str = "responses_websockets=2026-02-06";
const X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER: &str =
    "x-openai-internal-codex-responses-lite";
const REALTIME_CALLS_ENDPOINT: &str = "/realtime/calls";
const MEMORIES_SUMMARIZE_ENDPOINT: &str = "/memories/trace_summarize";
const WEBSOCKET_FALLBACK_COOLDOWN: Duration = Duration::from_mins(5);
#[cfg(test)]
pub(crate) const WEBSOCKET_CONNECT_TIMEOUT: Duration =
    Duration::from_millis(DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS);

fn session_telemetry_for_request(
    session_telemetry: &SessionTelemetry,
    request: &ResponsesApiRequest,
) -> SessionTelemetry {
    session_telemetry.clone().with_inference_request(
        request.service_tier.as_deref(),
        request
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.effort.as_ref()),
    )
}

/// Session-scoped state shared by all [`ModelClient`] clones.
///
/// This is intentionally kept minimal so `ModelClient` does not need to hold a full `Config`. Most
/// configuration is per turn and is passed explicitly to streaming/unary methods.
struct ModelClientState {
    thread_id: ThreadId,
    context_ids: ThreadContextIds,
    provider: SharedModelProvider,
    workspace_routing: WorkspaceRoutingContext,
    auth_env_telemetry: AuthEnvTelemetry,
    session_source: SessionSource,
    originator: String,
    model_verbosity: Option<VerbosityConfig>,
    content_item_kinds_enabled: bool,
    reasoning_effort_override_enabled: bool,
    enable_request_compression: bool,
    include_timing_metrics: bool,
    beta_features_header: Option<String>,
    concurrent_reasoning_summaries_enabled: bool,
    output_token_replay_enabled: bool,
    include_attestation: bool,
    attestation_provider: Option<Arc<dyn AttestationProvider>>,
    agent_identity_session_fallback: AgentIdentitySessionFallback,
    websocket: StdMutex<WebsocketState>,
    /// Last full tool list used for sampling, retained across turns and connection resets.
    last_inference_tools: StdMutex<Option<Arc<[ToolSpec]>>>,
}

impl std::fmt::Debug for ModelClientState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelClientState")
            .field("thread_id", &self.thread_id)
            .field("provider", &self.provider)
            .field("workspace_routing", &self.workspace_routing)
            .field("auth_env_telemetry", &self.auth_env_telemetry)
            .field("session_source", &self.session_source)
            .field("originator", &self.originator)
            .field("model_verbosity", &self.model_verbosity)
            .field(
                "content_item_kinds_enabled",
                &self.content_item_kinds_enabled,
            )
            .field(
                "reasoning_effort_override_enabled",
                &self.reasoning_effort_override_enabled,
            )
            .field(
                "enable_request_compression",
                &self.enable_request_compression,
            )
            .field("include_timing_metrics", &self.include_timing_metrics)
            .field("beta_features_header", &self.beta_features_header)
            .field(
                "concurrent_reasoning_summaries_enabled",
                &self.concurrent_reasoning_summaries_enabled,
            )
            .field(
                "output_token_replay_enabled",
                &self.output_token_replay_enabled,
            )
            .field("include_attestation", &self.include_attestation)
            .field("attestation_provider", &self.attestation_provider)
            .field(
                "agent_identity_session_fallback",
                &self.agent_identity_session_fallback,
            )
            .field("websocket", &self.websocket)
            .field("last_inference_tools", &self.last_inference_tools)
            .finish()
    }
}

enum ClientRouting {
    Workspace,
    ConfiguredProvider,
}

pub(crate) fn is_local_connector_result_gateway(base_url: &str) -> bool {
    let url = base_url.strip_suffix('/').unwrap_or(base_url);
    matches!(
        url,
        codex_model_provider_info::CHATGPT_CODEX_BASE_URL
            | "https://chatgpt-staging.com/backend-api/codex"
    )
}

#[derive(Debug, PartialEq)]
struct ResultBodyDestination {
    owner: AuthOwner,
}

fn sampling_result_destination(
    setup: &CurrentClientSetup,
    include_internal: bool,
    responses_headers: &ApiHeaderMap,
) -> Option<ResultBodyDestination> {
    if !include_internal
        || !responses_headers.is_empty()
        || setup
            .api_provider
            .query_params
            .as_ref()
            .is_some_and(|params| !params.is_empty())
    {
        return None;
    }
    let owner = setup
        .auth_owner
        .as_ref()
        .filter(|owner| owner.is_current())?
        .clone();
    let headers = &setup.api_provider.headers;
    (matches!(
        setup.auth.as_ref(),
        Some(CodexAuth::Chatgpt(_) | CodexAuth::ChatgptAuthTokens(_))
    ) && is_local_connector_result_gateway(&setup.api_provider.base_url)
        && headers.keys().all(|name| {
            matches!(
                name.as_str(),
                codex_model_provider::ACCOUNT_ROUTING_HEADER
                    | codex_model_provider_info::RESIDENCY_HEADER_NAME
            ) || ExecutedToolCalls::is_result_body_provider_header(name.as_str())
        }))
    .then_some(ResultBodyDestination { owner })
}

fn allows_tls_websocket_session_attribution(base_url: &str) -> bool {
    let Ok(mut url) = url::Url::parse(base_url) else {
        return false;
    };
    if url.scheme() == "wss" && url.set_scheme("https").is_err() {
        return false;
    }
    codex_http_client::is_openai_api_url(url.as_str())
}

#[derive(Clone, Copy)]
struct RequestRouteTelemetry {
    endpoint: &'static str,
}

impl RequestRouteTelemetry {
    fn for_endpoint(endpoint: &'static str) -> Self {
        Self { endpoint }
    }
}

/// Installed on the reviewer using the reviewed thread’s MAv2 review settings.
pub(crate) struct QuoteGuardianReplies;

/// A session-scoped client for model-provider API calls.
///
/// This holds configuration and state that should be shared across turns within a Codex session
/// (auth, provider selection, thread id, and transport fallback state).
///
/// After a temporary HTTP fallback, the next foreground request past the cooldown starts
/// with a fresh WebSocket. An upgrade rejected with HTTP 426 disables WebSockets for the
/// rest of the session.
///
/// Turn-scoped settings (model selection, reasoning controls, telemetry context, and turn
/// metadata) are passed explicitly to the relevant methods to keep turn lifetime visible at the
/// call site.
#[derive(Debug, Clone)]
pub struct ModelClient {
    quote_guardian_replies: bool,
    usage_attribution_policy: UsageAttributionPolicy,
    state: Arc<ModelClientState>,
    agent_identity_policy: AgentIdentityAuthPolicy,
    prompt_cache_key_policy: PromptCacheKey,
    session_id_override: Option<String>,
    codex_responses_headers: Option<Arc<CodexResponsesHeaders>>,
    event_sender: Option<Sender<ProtocolEvent>>,
    http_client_factory: HttpClientFactory,
    restored_history: bool,
    request_contributors: Vec<Arc<dyn codex_extension_api::ModelRequestContributor>>,
    budget_policy: Option<crate::rollout_budget::ThreadBudgetPolicy>,
    executed_tool_calls: Option<ExecutedToolCalls>,
    // Resolved once when the session is created, like other session feature flags.
    cyber_policy: cyber_access_program::SessionPolicy,
    required_cyber_access_programs: Option<Arc<cyber_access_program::RequiredCyberAccessPrograms>>,
}

/// A turn-scoped streaming session created from a [`ModelClient`].
///
/// The session establishes a Responses WebSocket connection lazily and reuses it across multiple
/// requests within the turn. Runtime-authenticated requests reconnect between requests to
/// revalidate the registered credential source. It also caches per-turn state:
///
/// - The last full request, so subsequent calls can reuse incremental websocket request payloads
///   only when the current request is an incremental extension of the previous one.
/// - The `x-codex-turn-state` sticky-routing token, which must be replayed for all requests within
///   the same turn.
///
/// Create a fresh `ModelClientSession` for each Codex turn. Reusing it across turns would replay
/// the previous turn's sticky-routing token into the next turn, which violates the client/server
/// contract and can cause routing bugs.
pub struct ModelClientSession {
    client: ModelClient,
    websocket_session: WebsocketSession,
    /// Startup keeps the generation it checked out. Only a real request can adopt a newer one.
    websocket_generation: u64,
    /// Turn state for HTTP pooling and sticky routing.
    ///
    /// A `OnceLock` stores the turn state value received from the server
    /// on turn start via the `x-codex-turn-state` response header. Once set, this value
    /// should be sent back to the server in the `x-codex-turn-state` request header for
    /// all subsequent requests within the same turn to maintain sticky routing.
    ///
    /// This is a contract between the client and server: we receive it at turn start,
    /// keep sending it unchanged between turn requests (e.g., for retries, incremental
    /// appends, or continuation requests), and must not send it between different turns.
    /// An auth ownership change clears it so the new owner gets fresh routing state.
    turn_state: ResponsesTurnState,
}

/// Executes HTTP Responses requests without owning a turn's WebSocket state.
pub(crate) struct ResponsesHttpExecutor<'a> {
    client: &'a ModelClient,
}

#[derive(Debug, Clone)]
struct LastResponse {
    response_id: String,
    items_added: Vec<ResponseItem>,
}

struct WebsocketContinuation {
    response_id: String,
    items: Vec<ResponseItem>,
    from_untraced_warmup: bool,
}

#[derive(Debug, Default)]
struct WebsocketState {
    cached: WebsocketSession,
    fallback: Option<HttpFallback>,
    generation: u64,
}

impl WebsocketState {
    fn is_current(&self, generation: u64) -> bool {
        self.fallback.is_none() && self.generation == generation
    }
}

#[derive(Debug, Clone, Copy)]
enum HttpFallback {
    Until(TokioInstant),
    Session,
}

#[derive(Debug, Default)]
struct WebsocketSession {
    connection: Option<ApiWebSocketConnection>,
    session_attribution_route_allowed: bool,
    // Outer None means no successful handshake yet. The inner revision is optional for
    // providers without managed auth. Keep it across resets so retries compare to the last socket.
    last_connected_auth_revision: Option<Option<u64>>,
    responses_headers: ApiHeaderMap,
    parent_routing_affinity: Option<codex_http_client::ChatGptRoutingAffinity>,
    runtime_id: Option<String>,
    /// Owner of the cached state, including before a connection is opened.
    auth_owner: Option<AuthOwner>,
    connection_key: Option<ResponsesConnectionKey>,
    last_request: Option<Arc<ResponsesApiRequest>>,
    last_response_rx: Option<oneshot::Receiver<LastResponse>>,
    last_response_from_untraced_warmup: bool,
    connection_reused: StdMutex<bool>,
    continuation_reset_reason: Option<&'static str>,
}

// Continuation diagnostics use bounded labels, never request contents or identifiers.
#[derive(Debug, PartialEq, Eq)]
enum NonIncrementalReason {
    NoPreviousRequest,
    NoPreviousResponse,
    NoPreviousResponseId,
    RequestPropertyChanged {
        reason: &'static str,
    },
    InputShortened {
        previous: &'static str,
    },
    InputMismatch {
        previous: &'static str,
        current: &'static str,
    },
}

impl NonIncrementalReason {
    fn as_str(&self) -> &'static str {
        match self {
            Self::NoPreviousRequest => "no_previous_request",
            Self::NoPreviousResponse => "no_previous_response",
            Self::NoPreviousResponseId => "no_previous_response_id",
            Self::RequestPropertyChanged { reason } => reason,
            Self::InputShortened { .. } => "input_shortened",
            Self::InputMismatch { .. } => "input_mismatch",
        }
    }

    fn item_types(&self) -> (&'static str, &'static str) {
        match self {
            Self::InputShortened { previous } => (previous, "none"),
            Self::InputMismatch { previous, current } => (previous, current),
            Self::NoPreviousRequest
            | Self::NoPreviousResponse
            | Self::NoPreviousResponseId
            | Self::RequestPropertyChanged { .. } => ("none", "none"),
        }
    }
}

// This is intentionally not a `PartialEq` implementation: request equality includes `input` and
// `client_metadata`, while websocket reuse compares input and late tool-result metadata separately.
// Access programs are authorized per response, including continuations, without replaying input.
// Request country is also per response and travels on every continuation.
// Keep the destructuring exhaustive so new request fields require an explicit reuse decision.
fn responses_request_properties_mismatch(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> Option<&'static str> {
    let ResponsesApiRequest {
        model: previous_model,
        input: _,
        tools: previous_tools,
        tool_choice: previous_tool_choice,
        parallel_tool_calls: previous_parallel_tool_calls,
        reasoning: previous_reasoning,
        store: previous_store,
        stream: previous_stream,
        stream_options: _,
        include: previous_include,
        service_tier: previous_service_tier,
        prompt_cache_key: previous_prompt_cache_key,
        prompt_cache_options: previous_prompt_cache_options,
        text: previous_text,
        client_metadata: _,
        access_programs: _,
        request_country: _,
    } = previous;
    let ResponsesApiRequest {
        model: current_model,
        input: _,
        tools: current_tools,
        tool_choice: current_tool_choice,
        parallel_tool_calls: current_parallel_tool_calls,
        reasoning: current_reasoning,
        store: current_store,
        stream: current_stream,
        stream_options: _,
        include: current_include,
        service_tier: current_service_tier,
        prompt_cache_key: current_prompt_cache_key,
        prompt_cache_options: current_prompt_cache_options,
        text: current_text,
        client_metadata: _,
        access_programs: _,
        request_country: _,
    } = current;

    // Stream options control delivery for this response, not the context
    // referenced by `previous_response_id`.
    let reason = if previous_model != current_model {
        "model_changed"
    } else if previous_tools != current_tools {
        "tools_changed"
    } else if previous_tool_choice != current_tool_choice {
        "tool_choice_changed"
    } else if previous_parallel_tool_calls != current_parallel_tool_calls {
        "parallel_tool_calls_changed"
    } else if previous_reasoning != current_reasoning {
        "reasoning_changed"
    } else if previous_store != current_store {
        "store_changed"
    } else if previous_stream != current_stream {
        "stream_changed"
    } else if previous_include != current_include {
        "include_changed"
    } else if previous_service_tier != current_service_tier {
        "service_tier_changed"
    } else if previous_prompt_cache_key != current_prompt_cache_key {
        "prompt_cache_key_changed"
    } else if previous_prompt_cache_options != current_prompt_cache_options {
        "prompt_cache_options_changed"
    } else if previous_text != current_text {
        "text_changed"
    } else {
        return None;
    };
    Some(reason)
}

fn response_items_equal_ignoring_internal_metadata(
    previous: &ResponseItem,
    current: &ResponseItem,
) -> bool {
    if previous == current {
        return true;
    }

    // Late results update an already-sent output. A delta cannot carry that update.
    if !previous.has_same_tool_result_metadata(current) {
        return false;
    }

    let mut previous = previous.clone();
    previous.clear_internal_chat_message_metadata_passthrough();
    let mut current = current.clone();
    current.clear_internal_chat_message_metadata_passthrough();
    previous == current
}

impl WebsocketSession {
    fn reset(&mut self, reason: Option<&'static str>) {
        // Per-socket backend metrics call a resend after reconnect "initial".
        // Retain the loss reason across reconnects/turns until the next send.
        let continuation_reset_reason = self
            .continuation_reset_reason
            .or_else(|| self.last_request.as_ref().and(reason));
        *self = Self {
            auth_owner: self.auth_owner.clone(),
            continuation_reset_reason,
            last_connected_auth_revision: self.last_connected_auth_revision,
            ..Default::default()
        };
    }

    fn set_connection_reused(&self, connection_reused: bool) {
        *self
            .connection_reused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = connection_reused;
    }

    fn connection_reused(&self) -> bool {
        *self
            .connection_reused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Generation settings shared by HTTP and WebSocket, including transport fallback.
#[derive(Clone)]
pub(crate) struct SamplingOptions {
    pub(crate) reasoning_effort: Option<ReasoningEffortConfig>,
    pub(crate) reasoning_summary: ReasoningSummaryConfig,
    pub(crate) service_tier: Option<String>,
}

enum WebsocketStreamOutcome {
    Stream(Box<OpenedModelResponse>),
    FallbackToHttp,
}

/// Result of opening a WebRTC Realtime call.
///
/// The SDP answer goes back to the client. The call id and auth headers stay on the server so the
/// ordinary Realtime WebSocket machinery can join the same in-progress call as a sideband
/// controller.
pub(crate) struct RealtimeWebrtcCallStart {
    pub(crate) sdp: String,
    pub(crate) call_id: String,
    pub(crate) sideband_headers: ApiHeaderMap,
    pub(crate) sideband_auth: SharedAuthProvider,
    pub(crate) sideband_http_client_factory: HttpClientFactory,
}

impl ModelClient {
    #[allow(clippy::too_many_arguments)]
    /// Creates a new session-scoped `ModelClient`.
    ///
    /// All arguments are expected to be stable for the lifetime of a Codex session. Per-turn values
    /// are passed to [`ModelClientSession::stream`] (and other turn-scoped methods) explicitly. The
    /// HTTP client factory must come from the effective session configuration so every transport
    /// observes the resolved outbound proxy policy.
    pub fn new(
        model_provider: SharedModelProvider,
        agent_identity_policy: AgentIdentityAuthPolicy,
        thread_id: ThreadId,
        context_ids: ThreadContextIds,
        session_source: SessionSource,
        originator: String,
        model_verbosity: Option<VerbosityConfig>,
        content_item_kinds_enabled: bool,
        reasoning_effort_override_enabled: bool,
        enable_request_compression: bool,
        include_timing_metrics: bool,
        beta_features_header: Option<String>,
        concurrent_reasoning_summaries_enabled: bool,
        output_token_replay_enabled: bool,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
        http_client_factory: HttpClientFactory,
        workspace_routing: WorkspaceRoutingContext,
        request_contributors: Vec<Arc<dyn codex_extension_api::ModelRequestContributor>>,
    ) -> Self {
        let codex_api_key_env_enabled = model_provider
            .auth_manager()
            .as_ref()
            .is_some_and(|manager| manager.codex_api_key_env_enabled());
        let auth_env_telemetry =
            collect_auth_env_telemetry(model_provider.info(), codex_api_key_env_enabled);
        let include_attestation = model_provider.supports_attestation();
        // Fixed-effort workers use request-level effort even when managed requirements
        // pin the feature on. Share this decision with update injection and pinning.
        let memory_consolidation = matches!(
            &session_source,
            SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
                | SessionSource::SubAgent(SubAgentSource::MemoryConsolidation)
        );
        let reasoning_effort_override_enabled = reasoning_effort_override_enabled
            && !crate::guardian::is_basic_session_source(&session_source)
            && !memory_consolidation;
        Self {
            quote_guardian_replies: false,
            state: Arc::new(ModelClientState {
                thread_id,
                context_ids,
                provider: model_provider,
                workspace_routing,
                auth_env_telemetry,
                session_source,
                originator,
                model_verbosity,
                content_item_kinds_enabled,
                reasoning_effort_override_enabled,
                enable_request_compression,
                include_timing_metrics,
                beta_features_header,
                concurrent_reasoning_summaries_enabled,
                output_token_replay_enabled,
                include_attestation,
                attestation_provider,
                agent_identity_session_fallback: AgentIdentitySessionFallback::default(),
                websocket: StdMutex::default(),
                last_inference_tools: StdMutex::new(None),
            }),
            agent_identity_policy,
            prompt_cache_key_policy: PromptCacheKey::default(),
            session_id_override: None,
            codex_responses_headers: None,
            usage_attribution_policy: UsageAttributionPolicy::default(),
            event_sender: None,
            http_client_factory,
            restored_history: false,
            request_contributors,
            budget_policy: None,
            executed_tool_calls: None,
            cyber_policy: cyber_access_program::SessionPolicy::DETACHED,
            required_cyber_access_programs: None,
        }
    }

    pub(crate) fn with_executed_tool_calls(mut self, recorder: ExecutedToolCalls) -> Self {
        self.executed_tool_calls = Some(recorder);
        self
    }

    pub(crate) fn with_budget_policy(
        mut self,
        policy: crate::rollout_budget::ThreadBudgetPolicy,
    ) -> Self {
        self.budget_policy = Some(policy);
        self
    }

    pub(crate) fn reasoning_effort_override_enabled(&self, model_info: &ModelInfo) -> bool {
        self.state.reasoning_effort_override_enabled
            && self.state.provider.info().is_openai()
            && model_info.supports_reasoning_effort_updates
    }

    pub(crate) fn with_restored_history(mut self, restored_history: bool) -> Self {
        self.restored_history = restored_history;
        self
    }

    /// Stage-one extraction runs outside a thread. Give its dedicated client the
    /// same access policy as the memory consolidation agent. Use the catalog
    /// that resolved the extraction model, without inheriting a turn selection.
    pub fn with_memory_access_policy(
        mut self,
        config: &crate::config::Config,
        thread: &crate::CodexThread,
    ) -> Self {
        self.cyber_policy = cyber_access_program::SessionPolicy::for_session(
            config,
            &SessionSource::Internal(InternalSessionSource::MemoryConsolidation),
            codex_extension_api::SessionIsolation::Inherit,
            &thread.session.services.models_manager,
        );
        self
    }

    pub(crate) fn with_session_context(
        mut self,
        prompt_cache_key: PromptCacheKey,
        session_id_override: Option<String>,
        event_sender: Sender<ProtocolEvent>,
        thread_extension_data: &codex_extension_api::ExtensionData,
        cyber_policy: cyber_access_program::SessionPolicy,
        required_cyber_access_programs: Option<
            Arc<cyber_access_program::RequiredCyberAccessPrograms>,
        >,
    ) -> Self {
        self.prompt_cache_key_policy = prompt_cache_key;
        self.session_id_override = session_id_override;
        self.event_sender = Some(event_sender);
        if let Some(fallback) = thread_extension_data.remove::<HttpFallback>() {
            self.websocket_state().fallback = Some(*fallback);
        }
        self.codex_responses_headers = thread_extension_data.get::<CodexResponsesHeaders>();
        self.usage_attribution_policy = thread_extension_data
            .get::<UsageAttributionPolicy>()
            .map(|policy| *policy)
            .unwrap_or_default();
        self.cyber_policy = cyber_policy;
        self.required_cyber_access_programs = required_cyber_access_programs;
        self
    }

    fn request_access_programs(
        &self,
        prompt: &Prompt,
        setup: &CurrentClientSetup,
        generation_model: Option<&ModelInfo>,
    ) -> Result<Option<codex_api::AccessPrograms>> {
        if let Some(saved) = &prompt.saved_program
            && setup.auth_owner.as_ref() != Some(saved.validate()?)
        {
            return Err(CodexErr::TurnAborted);
        }
        let programs = self.cyber_policy.resolve(
            setup.auth.as_ref(),
            prompt
                .retry_route
                .as_ref()
                .map(|_| cyber_fallback::TARGET_PROGRAM)
                .or(prompt.cyber_access_program),
            // A host requirement or saved choice must never be satisfied by a default.
            generation_model.filter(|_| {
                self.required_cyber_access_programs.is_none() && prompt.saved_program.is_none()
            }),
        )?;
        self.validate_required_cyber_access_program(programs)?;
        Ok(programs)
    }

    pub(crate) fn validate_required_cyber_access_program(
        &self,
        programs: Option<codex_api::AccessPrograms>,
    ) -> Result<()> {
        if let Some(required) = &self.required_cyber_access_programs
            && !required
                .allowed
                .iter()
                .any(|program| programs == Some((*program).into()))
        {
            return Err(CodexErr::InvalidRequest(
                "this thread requires an allowed explicit access program".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn prompt_cache_key_policy(&self) -> PromptCacheKey {
        self.prompt_cache_key_policy.clone()
    }

    /// The caller's policy controls the request body independently of the session-id header.
    fn prompt_cache_key(&self, metadata: &CodexResponsesMetadata) -> Option<String> {
        match &self.prompt_cache_key_policy {
            PromptCacheKey::SessionDerived => Some(self.session_derived_cache_key(metadata)),
            PromptCacheKey::Custom(key) => Some(key.clone()),
            PromptCacheKey::Omit => None,
        }
    }

    fn session_derived_cache_key(&self, metadata: &CodexResponsesMetadata) -> String {
        if let Some(session_id) = &self.session_id_override {
            return session_id.clone();
        }

        if let SessionSource::Internal(source) = &self.state.session_source
            && let Some(parent_thread_id) = metadata.parent_thread_id
        {
            return format!("{source}:{parent_thread_id}");
        }

        metadata.session_id.clone()
    }

    // ChatGPT derives cache affinity from the Responses session-id header. Keep the
    // actual session identity in turn metadata, hooks, and history/notes requests.
    fn responses_session_id(&self, metadata: &CodexResponsesMetadata) -> String {
        if self.state.session_source.is_non_root_agent() {
            metadata.session_id.clone()
        } else {
            self.session_derived_cache_key(metadata)
        }
    }

    /// Creates a fresh turn-scoped streaming session.
    ///
    /// This constructor does not perform network I/O itself; the session opens a websocket lazily
    /// when the first stream request is issued.
    pub fn new_session(&self) -> ModelClientSession {
        let auth_owner = self.auth_owner();
        let (mut websocket_session, websocket_generation) = {
            let mut state = self.websocket_state();
            (std::mem::take(&mut state.cached), state.generation)
        };
        if websocket_session.auth_owner != auth_owner {
            // Drop the old owner's cache before this turn can establish fresh routing state.
            websocket_session.reset(Some("other"));
            websocket_session.auth_owner = auth_owner;
        }
        ModelClientSession {
            client: self.clone(),
            turn_state: ResponsesTurnState::new(
                websocket_session.auth_owner.clone(),
                /*token*/ None,
            ),
            websocket_session,
            websocket_generation,
        }
    }

    pub(crate) fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        self.state.provider.auth_manager()
    }

    pub(crate) fn auth_owner(&self) -> Option<AuthOwner> {
        codex_model_provider::request_auth_owner(self.state.provider.as_ref())
    }

    fn websocket_state(&self) -> std::sync::MutexGuard<'_, WebsocketState> {
        self.state
            .websocket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Copy the provider capability and fallback separately so a child can recover at
    /// the original deadline without changing the parent's transport.
    pub(crate) fn inherit_websocket_settings(
        &self,
        provider: &mut ModelProviderInfo,
        init: &mut codex_extension_api::ExtensionDataInit,
    ) {
        provider.supports_websockets &= self.state.provider.info().supports_websockets;
        if let Some(fallback) = self.websocket_state().fallback {
            init.insert(fallback);
        }
    }

    /// Only reconsider the transport between foreground requests. A long HTTP request or a
    /// Retry-After wait must not restart the WebSocket retry loop for that same request.
    pub(crate) fn retry_websocket_at_request_start(&self) {
        let mut state = self.websocket_state();
        if let Some(HttpFallback::Until(deadline)) = state.fallback
            && TokioInstant::now() >= deadline
        {
            // Startup prewarm can hold a socket outside the cache throughout fallback.
            // Only handshakes started after recovery may supply the next connection.
            state.generation += 1;
            state.fallback = None;
        }
    }

    async fn realtime_client_setup(
        &self,
        provider_info: &ModelProviderInfo,
        auth_context: &codex_model_provider::ProviderAuthContext,
        http_client_factory: HttpClientFactory,
        base_url: Option<&str>,
        headers: Option<&ApiHeaderMap>,
        call_setup: Option<&CurrentClientSetup>,
    ) -> Result<CurrentClientSetup> {
        self.validate_required_cyber_access_program(/*programs*/ None)?;
        // Realtime uses the OpenAI-compatible API protocol independently of the inference transport.
        let mut info = ModelProviderInfo {
            name: OPENAI_PROVIDER_NAME.to_owned(),
            aws: None,
            ..provider_info.clone()
        };
        if let Some(headers) = headers {
            info.http_headers = Some(
                headers
                    .iter()
                    .map(|(name, value)| {
                        value
                            .to_str()
                            .map(|value| (name.to_string(), value.to_string().into()))
                            .map_err(|_| CodexErr::InvalidRequest(format!("invalid {name} header")))
                    })
                    .collect::<Result<_>>()?,
            );
            info.env_http_headers = None;
        }
        if let Some(base_url) = base_url {
            let mut url = url::Url::parse(base_url).map_err(|error| {
                CodexErr::InvalidRequest(format!("invalid realtime URL: {error}"))
            })?;
            if url.scheme() == "wss" {
                url.set_scheme("https")
                    .map_err(|_| CodexErr::InvalidRequest("invalid realtime URL".into()))?;
            }
            // The voice WebSocket defaults to OpenAI. Clearing usage_url below also enables
            // voice for existing gateways, so check their destination before sending credentials.
            if let Some(gateway) = &info.gateway_oauth
                && (gateway.openai_delivery().is_some() || info.usage_url.is_some())
                && info
                    .base_url
                    .as_deref()
                    .and_then(|base_url| url::Url::parse(base_url).ok())
                    .is_none_or(|gateway_url| gateway_url.origin() != url.origin())
            {
                return Err(CodexErr::InvalidRequest(
                    "To use Realtime voice, point its WebSocket at your gateway. Replace https:// with \
                     wss:// in your model provider's base_url. For example, if base_url = \
                     \"https://gateway.example/v1\", set experimental_realtime_ws_base_url = \
                     \"wss://gateway.example/v1\". Use the same WSS host and port for per-call \
                     WebSocket overrides. If you set experimental_realtime_webrtc_call_base_url, \
                     use the gateway's HTTPS URL there."
                        .into(),
                ));
            }
            info.base_url = Some(url.to_string());
        }
        // The temporary OpenAI provider used for voice cannot have a custom usage endpoint.
        info.usage_url = None;
        if info
            .base_url
            .as_deref()
            .is_none_or(codex_runtime_agent_instance::is_openai_api_url)
        {
            info.requires_openai_auth = true;
        }
        let provider = auth_context.model_provider(info.clone());
        if let Some(call_setup) = call_setup
            && call_setup.runtime_id.is_none()
            && provider.runtime_auth().is_none()
        {
            // Call creation and its sideband share the captured credentials and account policy.
            return Ok(CurrentClientSetup {
                auth: call_setup.auth.clone(),
                auth_owner: call_setup.auth_owner.clone(),
                auth_revision: call_setup.auth_revision,
                api_provider: provider.api_provider_for_auth(call_setup.auth.as_ref())?,
                redirect_policy: call_setup.redirect_policy,
                api_auth: Arc::clone(&call_setup.api_auth),
                agent_identity_telemetry: call_setup.agent_identity_telemetry.clone(),
                runtime_id: None,
                http_client_factory,
            });
        }
        let mut setup = codex_model_provider::resolve_request(
            provider.as_ref(),
            Some(ProviderAuthScope {
                agent_identity_policy: self.agent_identity_policy,
                session_source: self.state.session_source.clone(),
                agent_identity_session_fallback: self.state.agent_identity_session_fallback.clone(),
            }),
            /*routing*/ None,
            http_client_factory,
        )
        .await?;
        if let (Some((runtime, mode)), Some(expected_auth)) = (
            provider.runtime_auth(),
            call_setup.and_then(|setup| setup.auth.as_ref()),
        ) {
            let credentials = provider.auth_manager();
            let runtime = codex_model_provider::select_runtime_provider(
                &info,
                credentials.as_ref(),
                runtime,
            )?;
            let selected = codex_model_provider::select_runtime_auth_for(
                &runtime,
                expected_auth,
                &setup.api_provider.headers,
            )
            .await?;
            setup.api_auth = provider
                .compose_auth(codex_model_provider::ResolvedProviderAuth {
                    credential: Some(selected.auth().clone()),
                    auth: selected.clone().into_auth_provider(*mode),
                    agent_identity_telemetry: setup.agent_identity_telemetry.clone(),
                    runtime: Some(selected.clone()),
                })
                .await?
                .auth;
            setup.auth = Some(selected.auth().clone());
            setup.auth_revision = Some(selected.change_state().generation);
            setup.auth_owner = Some(selected.auth_owner().clone());
            setup.runtime_id = Some(selected.runtime().id().to_string());
            setup.http_client_factory = selected
                .bind_http_client_factory(setup.http_client_factory)
                .map_err(|error| codex_api::map_api_error(error.into()))?;
        }
        Ok(setup)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_realtime_call_with_headers(
        &self,
        sdp: String,
        session_config: ApiRealtimeSessionConfig,
        mut extra_headers: ApiHeaderMap,
        api_provider_override: Option<ApiProvider>,
        sideband_base_url: &str,
        auth_context: &codex_model_provider::ProviderAuthContext,
        http_client_factory: HttpClientFactory,
    ) -> Result<RealtimeWebrtcCallStart> {
        let mut setup = self
            .realtime_client_setup(
                self.state.provider.info(),
                auth_context,
                http_client_factory,
                api_provider_override
                    .as_ref()
                    .map(|provider| provider.base_url.as_str()),
                api_provider_override
                    .as_ref()
                    .map(|provider| &provider.headers),
                /*call_setup*/ None,
            )
            .await?;
        if let Some(header_value) = self.generate_attestation_header_for().await {
            extra_headers.insert(X_OAI_ATTESTATION_HEADER, header_value);
        }
        if let Some(api_provider) = api_provider_override {
            setup.api_provider = api_provider;
        }
        let sideband = self
            .realtime_client_setup(
                self.state.provider.info(),
                auth_context,
                setup.http_client_factory.clone(),
                Some(sideband_base_url),
                Some(&setup.api_provider.headers),
                Some(&setup),
            )
            .await?;
        let transport = setup.http_transport(REALTIME_CALLS_ENDPOINT)?;
        let response = ApiRealtimeCallClient::new(transport, setup.api_provider, setup.api_auth)
            .create_with_session_and_headers(sdp, session_config, extra_headers.clone())
            .await
            .map_err(|error| self.state.provider.map_api_error(error))?;
        let mut sideband_headers = sideband.api_provider.headers;
        sideband_headers.extend(extra_headers);
        Ok(RealtimeWebrtcCallStart {
            sdp: response.sdp,
            call_id: response.call_id,
            sideband_headers,
            sideband_auth: sideband.api_auth,
            sideband_http_client_factory: sideband.http_client_factory,
        })
    }

    pub(crate) async fn realtime_sideband_auth(
        &self,
        mut extra_headers: ApiHeaderMap,
        base_url: &str,
        auth_context: &codex_model_provider::ProviderAuthContext,
        http_client_factory: HttpClientFactory,
    ) -> Result<(SharedAuthProvider, ApiHeaderMap, HttpClientFactory)> {
        let provider = self.state.provider.info();
        // Voice Backend must not inherit gateway credentials, headers or query parameters.
        let voice_backend_provider = crate::is_voice_backend_url(base_url)
            .then(|| ModelProviderInfo::create_openai_provider(Some(base_url.to_owned())));
        let provider = voice_backend_provider.as_ref().unwrap_or(provider);
        let setup = self
            .realtime_client_setup(
                provider,
                auth_context,
                http_client_factory,
                Some(base_url),
                /*headers*/ None,
                /*call_setup*/ None,
            )
            .await?;
        if voice_backend_provider.is_some()
            && !setup
                .auth
                .as_ref()
                .is_some_and(|auth| auth.is_chatgpt_auth() && auth.get_account_id().is_some())
        {
            return Err(CodexErr::InvalidRequest(
                "Voice Backend requires a signed-in ChatGPT account".into(),
            ));
        }
        if let Some(header_value) = self.generate_attestation_header_for().await {
            extra_headers.insert(X_OAI_ATTESTATION_HEADER, header_value);
        }
        let mut headers = setup.api_provider.headers;
        headers.extend(extra_headers);
        Ok((setup.api_auth, headers, setup.http_client_factory))
    }

    /// Builds memory summaries for each provided normalized raw memory.
    ///
    /// This is a unary call (no streaming) to `/v1/memories/trace_summarize`.
    ///
    /// The model selection, reasoning effort, and telemetry context are passed explicitly to keep
    /// `ModelClient` session-scoped.
    pub async fn summarize_memories(
        &self,
        raw_memories: Vec<ApiRawMemory>,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        session_telemetry: &SessionTelemetry,
    ) -> Result<Vec<ApiMemorySummarizeOutput>> {
        if raw_memories.is_empty() {
            return Ok(Vec::new());
        }
        self.validate_required_cyber_access_program(/*programs*/ None)?;

        let client_setup = self
            .current_client_setup(ClientRouting::ConfiguredProvider)
            .await?;
        let transport = client_setup.http_transport(MEMORIES_SUMMARIZE_ENDPOINT)?;
        let request_telemetry = Self::build_request_telemetry(
            session_telemetry,
            AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                PendingUnauthorizedRetry::default(),
            )
            .map_err(|error| self.state.provider.map_api_error(error))?,
            RequestRouteTelemetry::for_endpoint(MEMORIES_SUMMARIZE_ENDPOINT),
            self.state.auth_env_telemetry.clone(),
        );
        let client =
            ApiMemoriesClient::new(transport, client_setup.api_provider, client_setup.api_auth)
                .with_telemetry(Some(request_telemetry));

        let payload = ApiMemorySummarizeInput {
            model: model_info.slug.clone(),
            raw_memories,
            reasoning: effort
                .map(|effort| model_info.resolve_reasoning_effort(effort))
                .map(|effort| Reasoning {
                    effort: Some(effort),
                    summary: None,
                    context: None,
                }),
        };

        client
            .summarize_input(&payload, self.build_subagent_headers())
            .await
            .map_err(|error| self.state.provider.map_api_error(error))
    }

    fn build_subagent_headers(&self) -> ApiHeaderMap {
        let mut extra_headers = ApiHeaderMap::new();
        add_originator_header(&mut extra_headers, self.state.originator.as_str());
        if let Some(subagent) = subagent_header_value(&self.state.session_source)
            && let Ok(val) = HeaderValue::from_str(&subagent)
        {
            extra_headers.insert(X_OPENAI_SUBAGENT_HEADER, val);
        }
        if matches!(
            self.state.session_source,
            SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
        ) {
            extra_headers.insert(
                X_OPENAI_MEMGEN_REQUEST_HEADER,
                HeaderValue::from_static("true"),
            );
        }
        extra_headers
    }

    fn build_responses_compatibility_headers(
        &self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> ApiHeaderMap {
        let mut extra_headers = responses_metadata.compatibility_headers();
        if matches!(
            self.state.session_source,
            SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
        ) {
            extra_headers.insert(
                X_OPENAI_MEMGEN_REQUEST_HEADER,
                HeaderValue::from_static("true"),
            );
        }
        extra_headers
    }

    fn build_ws_client_metadata(
        &self,
        responses_metadata: &CodexResponsesMetadata,
        include_internal: bool,
        use_responses_lite: bool,
        session_attribution_route_allowed: bool,
    ) -> HashMap<String, String> {
        let mut client_metadata =
            responses_metadata.client_metadata(&self.state.originator, include_internal);
        if matches!(
            responses_metadata.request_kind,
            Some(CodexResponsesRequestKind::Turn)
        ) && session_attribution_route_allowed
            && let Some(session) = &responses_metadata.client_session
        {
            client_metadata.insert(CLIENT_SESSION_VIRTUAL_HEADER.to_string(), session.clone());
        }
        if use_responses_lite {
            client_metadata.insert(
                WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY.to_string(),
                "true".to_string(),
            );
        }
        client_metadata
    }

    async fn generate_attestation_header_for(&self) -> Option<HeaderValue> {
        if !self.state.include_attestation {
            return None;
        }

        self.state
            .attestation_provider
            .as_ref()?
            .header_for_request(AttestationContext {
                thread_id: self.state.thread_id,
            })
            .await
    }

    /// Builds request telemetry for unary API calls (e.g., Compact endpoint).
    fn build_request_telemetry(
        session_telemetry: &SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Arc<dyn RequestTelemetry> {
        let telemetry = Arc::new(ApiTelemetry::new(
            session_telemetry.clone(),
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
        ));
        let request_telemetry: Arc<dyn RequestTelemetry> = telemetry;
        request_telemetry
    }

    fn build_reasoning(
        &self,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
    ) -> Reasoning {
        Reasoning {
            effort: effort
                .or_else(|| model_info.default_reasoning_level.clone())
                .map(|effort| model_info.resolve_reasoning_effort(effort)),
            summary: (self.state.provider.capabilities().reasoning_summaries
                && model_info.supports_reasoning_summary_parameter
                && summary != ReasoningSummaryConfig::None)
                .then_some(summary),
            // When Responses Lite is disabled, omit context so Responses uses the default,
            // which is currently `current_turn`.
            context: model_info
                .use_responses_lite
                .then_some(ReasoningContext::AllTurns),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_responses_request(
        &self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        include_internal: bool,
    ) -> Result<ResponsesApiRequest> {
        let mut request = self.build_responses_request_base(
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
            include_internal,
        )?;
        request.client_metadata =
            Some(responses_metadata.client_metadata(&self.state.originator, include_internal));
        Ok(request)
    }

    // WebSocket frames fill in client metadata after connection setup, when the latest
    // workspace information is available. Avoid serializing the tool inventory twice.
    #[allow(clippy::too_many_arguments)]
    fn build_responses_request_base(
        &self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        include_internal: bool,
    ) -> Result<ResponsesApiRequest> {
        let mut input = prompt.get_formatted_input_for_request(model_info);
        if !self.reasoning_effort_override_enabled(model_info) {
            // Unsupported models and disabled overrides must also accept saved history.
            // Filter only the request copy; persisted history remains unchanged.
            input.retain(|item| !matches!(item, ResponseItem::ConfigurationUpdate { .. }));
        } else {
            input.dedup_by(|next, previous| {
                if matches!(next, ResponseItem::ConfigurationUpdate { .. })
                    && matches!(previous, ResponseItem::ConfigurationUpdate { .. })
                {
                    // Keep the latest update; dedup_by removes `next`.
                    std::mem::swap(previous, next);
                    true
                } else {
                    false
                }
            });
        }
        let is_openai = self.state.provider.info().is_openai();
        let request_ids = self.state.context_ids.request_ids(self.state.thread_id);
        let mut prefix = Vec::new();
        let replay_tool = responses_metadata.guardian_replay_tool.as_deref();
        if replay_tool.is_some() && !is_openai {
            return Err(CodexErr::InvalidRequest(
                "Encrypted MCP review requires OpenAI Responses".to_owned(),
            ));
        }
        let tools = if model_info.use_responses_lite || replay_tool.is_some() {
            // Responses uses deferred top-level tools to decrypt historical calls.
            // Putting those tools in additional_tools would activate them. An
            // additional_tools item also permits deferral without tool_search.
            let needs_activation = replay_tool.is_some()
                && !input
                    .iter()
                    .any(|item| matches!(item, ResponseItem::AdditionalTools { .. }));
            if !prompt.tools.is_empty() || needs_activation {
                let tools = create_tools_json_for_responses_lite(prompt.tools.iter())?;
                prefix.push(ResponseItem::AdditionalTools {
                    id: Some(request_ids.id_by_content("at", &serde_json::to_vec(&tools)?)),
                    role: "developer".to_string(),
                    tools: Arc::from(tools),
                });
            }
            replay_tool
                .map(|declaration| guardian_replay_tools(declaration, input.iter()))
                .transpose()?
        } else {
            Some(create_tools_raw_json_for_responses_api(&prompt.tools)?.into())
        };
        if !prompt.base_instructions.text.is_empty() {
            let mut instructions = ContextualUserFragment::into(BaseInstructionsFragment(
                prompt.base_instructions.text.clone(),
            ));
            instructions.set_id(Some(
                request_ids.id_by_content("msg", prompt.base_instructions.text.as_bytes()),
            ));
            prefix.push(instructions);
        }
        input.splice(0..0, prefix);
        if !model_info.use_responses_lite {
            // Only RLite accepts per-content attribution until the Responses API schema expands.
            for item in &mut input {
                item.clear_content_item_metadata();
            }
        }
        if !is_openai {
            for item in &mut input {
                item.clear_internal_chat_message_metadata_passthrough();
                if !matches!(
                    item,
                    ResponseItem::Reasoning { .. }
                        | ResponseItem::Compaction { .. }
                        | ResponseItem::ContextCompaction { .. }
                ) {
                    item.clear_encrypted_content();
                }
                if let ResponseItem::FunctionCall {
                    encrypted_function_args,
                    ..
                } = item
                {
                    *encrypted_function_args = None;
                }
            }
        }
        let reasoning = self.build_reasoning(model_info, effort, summary);
        let stream_options = (self.state.concurrent_reasoning_summaries_enabled
            && is_openai
            && reasoning.summary.is_some())
        .then_some(StreamOptions {
            reasoning_summary_delivery: codex_api::ReasoningSummaryDelivery::SequentialCutoff,
        });
        let mut include = vec!["reasoning.encrypted_content".to_string()];
        if self.state.output_token_replay_enabled && is_openai {
            include.push("output.encrypted_content".to_string());
        }
        let verbosity = if model_info.support_verbosity {
            self.state.model_verbosity.or(model_info.default_verbosity)
        } else {
            if self.state.model_verbosity.is_some() {
                warn!(
                    "model_verbosity is set but ignored as the model does not support verbosity: {}",
                    model_info.slug
                );
            }
            None
        };
        let text = create_text_param_for_request(
            verbosity,
            &prompt.output_schema,
            prompt.output_schema_strict,
        );
        let service_tier =
            service_tier_for_request(self.state.provider.info(), model_info, service_tier);
        if !include_internal {
            let captures_result_bodies = self.captures_result_bodies();
            for item in &mut input {
                item.clear_tool_result_metadata();
                if captures_result_bodies {
                    item.clear_tool_result_ids();
                }
            }
        }
        // Project only the request copy. Reviewer history keeps native IDs for deduplication.
        if self.quotes_guardian_replies() {
            for item in &mut input {
                if let Some(output) = codex_guardian_context::subagent_reply_output(item) {
                    *item = output;
                }
            }
        }
        let request = ResponsesApiRequest {
            model: model_info.slug.clone(),
            input,
            tools,
            tool_choice: "auto".to_string(),
            parallel_tool_calls: prompt.parallel_tool_calls && !model_info.use_responses_lite,
            reasoning: Some(reasoning),
            store: false,
            stream: true,
            stream_options,
            include,
            service_tier,
            prompt_cache_key: self.prompt_cache_key(responses_metadata),
            prompt_cache_options: prompt
                .prompt_cache_ttl
                .map(|ttl| codex_api::PromptCacheOptions { ttl }),
            text,
            client_metadata: None,
            access_programs: None,
            request_country: Default::default(),
        };
        Ok(request)
    }

    fn check_generation_start(&self, metadata: &CodexResponsesMetadata) -> Result<()> {
        if let Some(policy) = &self.budget_policy {
            let _ = metadata;
            policy.check_start()?;
        }
        Ok(())
    }

    fn prepare_response_items_for_request(&self, input: &mut [ResponseItem]) {
        for item in input {
            // A provider can echo a bare reserved prefix or return an opaque ID.
            if item
                .id()
                .is_some_and(|id| id.allocation().is_none() && !id.is_prefixed())
            {
                item.set_id(/*new_id*/ None);
            }
            if !self.state.content_item_kinds_enabled {
                item.clear_content_item_kinds();
            }
        }
    }

    /// Returns whether the Responses-over-WebSocket transport is active for this session.
    ///
    /// WebSocket use is controlled by provider capability and session-scoped fallback state.
    pub fn responses_websocket_enabled(&self) -> bool {
        self.active_websocket_generation().is_some()
    }

    fn active_websocket_generation(&self) -> Option<u64> {
        if !self.state.provider.info().supports_websockets {
            return None;
        }
        let state = self.websocket_state();
        state.fallback.is_none().then_some(state.generation)
    }

    /// Returns auth + provider configuration resolved from the current session auth state.
    ///
    /// This centralizes setup used by both prewarm and normal request paths so they stay in
    /// lockstep when auth/provider resolution changes.
    async fn current_client_setup(&self, routing: ClientRouting) -> Result<CurrentClientSetup> {
        self.provider_client_setup(routing, &self.state.provider)
            .await
    }

    async fn provider_client_setup(
        &self,
        routing: ClientRouting,
        provider: &SharedModelProvider,
    ) -> Result<CurrentClientSetup> {
        let routing = match routing {
            ClientRouting::Workspace => Some(&self.state.workspace_routing),
            ClientRouting::ConfiguredProvider => None,
        };
        codex_model_provider::resolve_request(
            provider.as_ref(),
            Some(ProviderAuthScope {
                agent_identity_policy: self.agent_identity_policy,
                session_source: self.state.session_source.clone(),
                agent_identity_session_fallback: self.state.agent_identity_session_fallback.clone(),
            }),
            routing,
            self.http_client_factory.clone(),
        )
        .await
    }

    fn prepared_prompt_for_trace(
        &self,
        attempt: &InferenceTraceAttempt,
        prompt: &Arc<Prompt>,
    ) -> Arc<Prompt> {
        let mut prepared = Arc::clone(prompt);
        if attempt.is_enabled()
            && let Some(recorder) = &self.executed_tool_calls
        {
            recorder.scope_request_metadata(|| &mut Arc::make_mut(&mut prepared).input);
        }
        prepared
    }

    fn captures_result_bodies(&self) -> bool {
        self.executed_tool_calls
            .as_ref()
            .is_some_and(ExecutedToolCalls::captures_result_bodies)
    }

    /// Collect bodies only after selecting the inference credentials and the physical input.
    fn sampling_result_bodies(
        &self,
        metadata: &CodexResponsesMetadata,
        destination: Option<&ResultBodyDestination>,
        input: &[ResponseItem],
    ) -> Vec<(usize, usize, Arc<ToolResultBody>)> {
        if matches!(metadata.request_kind, Some(CodexResponsesRequestKind::Turn))
            && let Some(turn_id) = metadata.turn_id.as_deref()
            && let Some(turn) = self
                .executed_tool_calls
                .as_ref()
                .and_then(|calls| calls.result_body_turn(turn_id))
        {
            let Some(destination) = destination else {
                return Vec::new();
            };
            return turn.for_input(input, &destination.owner);
        }
        Vec::new()
    }

    fn responses_headers(&self, auth: Option<&CodexAuth>, model: &str) -> ApiHeaderMap {
        self.codex_responses_headers
            .as_ref()
            .filter(|config| config.model == model && self.uses_codex_backend(auth))
            .map(|config| config.headers.clone())
            .unwrap_or_default()
    }

    pub(crate) fn with_guardian_reply_rendering(mut self, enabled: bool) -> Self {
        self.quote_guardian_replies =
            enabled && crate::guardian::is_basic_session_source(&self.state.session_source);
        self
    }

    pub(crate) fn quotes_guardian_replies(&self) -> bool {
        self.quote_guardian_replies
    }

    fn uses_codex_backend(&self, auth: Option<&CodexAuth>) -> bool {
        let provider = self.state.provider.info();
        auth.is_some_and(CodexAuth::uses_codex_backend)
            && provider.is_openai()
            && provider.requires_openai_auth
            && provider.env_key.is_none()
            && provider.experimental_bearer_token.is_none()
            && provider.auth.is_none()
            && provider.aws.is_none()
    }

    fn set_guardian_metadata(
        &self,
        metadata: &mut Option<HashMap<String, String>>,
        parent_response_id: Option<&str>,
        auth: Option<&CodexAuth>,
        responses_headers: &ApiHeaderMap,
    ) {
        if let Some(metadata) = metadata.as_mut() {
            metadata.remove("guardian_credits_requested");
            metadata.remove("parent_response_id");
        }
        let guardian_reviewer = is_guardian_reviewer(responses_headers);
        if guardian_reviewer && let Some(parent_response_id) = parent_response_id {
            metadata.get_or_insert_with(HashMap::new).insert(
                "parent_response_id".to_owned(),
                parent_response_id.to_owned(),
            );
        }
        if !guardian_reviewer
            && !crate::guardian::is_basic_session_source(&self.state.session_source)
            && matches!(
                auth,
                Some(CodexAuth::Chatgpt(_) | CodexAuth::ChatgptAuthTokens(_))
            )
            && self.uses_codex_backend(auth)
        {
            metadata
                .get_or_insert_with(HashMap::new)
                .insert("guardian_credits_requested".to_owned(), "true".to_owned());
        }
    }

    fn build_routing_hint_header(
        &self,
        auth: Option<&CodexAuth>,
        responses_headers: &ApiHeaderMap,
        model: &str,
        service_tier: Option<&str>,
    ) -> Option<HeaderValue> {
        if !self.uses_codex_backend(auth) || is_guardian_reviewer(responses_headers) {
            return None;
        }

        let routing_hint = match service_tier {
            Some(tier) => format!("model={model};tier={tier}"),
            None => format!("model={model}"),
        };
        HeaderValue::from_str(&routing_hint).ok()
    }

    pub(crate) async fn prewarm_auth(&self) -> Result<()> {
        self.current_client_setup(ClientRouting::Workspace)
            .await
            .map(|_| ())
    }

    /// Opens a websocket connection using the same header and telemetry wiring as normal turns.
    ///
    /// Both startup prewarm and in-turn `needs_new` reconnects call this path so handshake
    /// behavior remains consistent across both flows.
    #[allow(clippy::too_many_arguments)]
    async fn connect_websocket(
        &self,
        session_telemetry: &SessionTelemetry,
        api_provider: codex_api::Provider,
        api_auth: SharedAuthProvider,
        http_client_factory: &HttpClientFactory,
        responses_metadata: &CodexResponsesMetadata,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        mut headers: ApiHeaderMap,
        parent_routing_affinity: Option<&codex_http_client::ChatGptRoutingAffinity>,
        reauth: bool,
    ) -> std::result::Result<ApiWebSocketConnection, ApiError> {
        if auth_context.auth_header_attached {
            add_responses_installation_id(&mut headers, &api_provider, responses_metadata);
        }
        inject_span_w3c_trace_headers(&tracing::Span::current(), &mut headers);
        if let Some(affinity) = parent_routing_affinity {
            let uri = api_provider
                .websocket_url_for_path(RESPONSES_PATH)
                .map_err(|err| ApiError::Stream(format!("failed to build websocket URL: {err}")))?
                .as_str()
                .parse::<http::Uri>()
                .map_err(|err| ApiError::Stream(format!("invalid websocket URI: {err}")))?;
            let cookies = headers
                .get(http::header::COOKIE)
                .cloned()
                .or_else(|| api_provider.headers.get(http::header::COOKIE).cloned())
                .or_else(|| http_client_factory.chatgpt_cookie_header(&uri));
            if let Some(cookies) = affinity.merge_cookie_header(&uri, cookies.as_ref()) {
                headers.insert(http::header::COOKIE, cookies);
            }
        }
        let websocket_telemetry = ModelClientSession::build_websocket_telemetry(
            session_telemetry,
            auth_context.clone(),
            request_route_telemetry,
            self.state.auth_env_telemetry.clone(),
        );
        let websocket_connect_timeout = self.state.provider.info().websocket_connect_timeout();
        let start = Instant::now();
        let result = match tokio::time::timeout(
            websocket_connect_timeout,
            ApiWebSocketResponsesClient::new(
                with_default_stream_exclusions(api_provider),
                api_auth,
            )
            .connect(
                http_client_factory,
                headers,
                codex_login::default_client::default_headers(),
                /*turn_state*/ None,
                Some(websocket_telemetry),
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ApiError::Transport(TransportError::Timeout)),
        };
        let error_message = result.as_ref().err().map(telemetry_api_error_message);
        let response_debug = result
            .as_ref()
            .err()
            .map(extract_response_debug_context_from_api_error)
            .unwrap_or_default();
        let status = result.as_ref().err().and_then(api_error_http_status);
        session_telemetry.record_websocket_connect(
            start.elapsed(),
            status,
            error_message.as_deref(),
            auth_context.auth_header_attached,
            auth_context.auth_header_name,
            auth_context.retry_after_unauthorized,
            auth_context.recovery_mode,
            auth_context.recovery_phase,
            request_route_telemetry.endpoint,
            reauth,
            response_debug.request_id.as_deref(),
            response_debug.cf_ray.as_deref(),
            response_debug.auth_error.as_deref(),
            response_debug.auth_error_code.as_deref(),
            auth_context.agent_identity_telemetry(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: request_route_telemetry.endpoint,
                auth_header_attached: auth_context.auth_header_attached,
                auth_header_name: auth_context.auth_header_name,
                auth_mode: auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(auth_context.retry_after_unauthorized),
                auth_recovery_mode: auth_context.recovery_mode,
                auth_recovery_phase: auth_context.recovery_phase,
                auth_connection_reused: Some(false),
                auth_request_id: response_debug.request_id.as_deref(),
                auth_cf_ray: response_debug.cf_ray.as_deref(),
                auth_error: response_debug.auth_error.as_deref(),
                auth_error_code: response_debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: auth_context
                    .retry_after_unauthorized
                    .then_some(result.is_ok()),
                auth_recovery_followup_status: auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.state.auth_env_telemetry,
        );
        result
    }

    /// Builds websocket handshake headers for both prewarm and turn-time reconnect.
    async fn build_websocket_headers(
        &self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> ApiHeaderMap {
        let mut headers = build_responses_headers(
            self.state.beta_features_header.as_deref(),
            self.usage_attribution_policy,
            /*turn_state*/ None,
        );
        add_originator_header(&mut headers, self.state.originator.as_str());
        if let Ok(header_value) = HeaderValue::from_str(&responses_metadata.thread_id) {
            headers.insert("x-client-request-id", header_value);
        }
        headers.extend(build_session_headers(
            Some(self.responses_session_id(responses_metadata)),
            Some(responses_metadata.thread_id.to_string()),
        ));
        headers.extend(self.build_responses_compatibility_headers(responses_metadata));
        if let Some(routing_hint) = &responses_metadata.routing_hint {
            headers.insert(X_CODEX_ROUTING_HINT_HEADER, routing_hint.clone());
        }
        if let Some(header_value) = self.generate_attestation_header_for().await {
            headers.insert(X_OAI_ATTESTATION_HEADER, header_value);
        }
        headers.insert(
            OPENAI_BETA_HEADER,
            HeaderValue::from_static(RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE),
        );
        if self.state.include_timing_metrics {
            headers.insert(
                X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER,
                HeaderValue::from_static("true"),
            );
        }
        headers
    }
}

impl Drop for ModelClientSession {
    fn drop(&mut self) {
        let mut state = self.client.websocket_state();
        if state.is_current(self.websocket_generation) {
            state.cached = std::mem::take(&mut self.websocket_session);
        }
    }
}

impl ModelClientSession {
    pub(crate) fn is_websocket_generation_active(&self) -> bool {
        self.client.active_websocket_generation() == Some(self.websocket_generation)
    }

    /// Keep the connection and routing state while forcing the next request to send full input.
    pub(crate) fn discard_websocket_continuation(&mut self, reason: &'static str) {
        self.websocket_session.last_response_rx = None;
        self.websocket_session.continuation_reset_reason = Some(reason);
    }

    /// A new route cannot continue the original server response or reuse its
    /// sticky routing token. Keep this session's auth and transport policy.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the sampling loop in the next PR")
    )]
    pub(crate) fn begin_model_fallback(&mut self) {
        self.websocket_session.reset(Some("model_change"));
        self.turn_state = ResponsesTurnState::new(self.client.auth_owner(), /*token*/ None);
    }

    pub(crate) fn inference_tools_changed(&self, tools: &Arc<[ToolSpec]>) -> bool {
        let previous = self
            .client
            .state
            .last_inference_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(Arc::clone(tools));
        previous.is_some_and(|previous| previous != *tools)
    }
}

impl<'a> ResponsesHttpExecutor<'a> {
    pub(crate) fn new(client: &'a ModelClient) -> Self {
        Self { client }
    }

    #[allow(clippy::too_many_arguments)]
    /// Builds shared Responses API transport options and request-body options.
    ///
    /// Keeping option construction in one place ensures request-scoped headers are consistent
    /// regardless of transport choice.
    async fn build_responses_options(
        &self,
        turn_state: &Arc<OnceLock<String>>,
        responses_metadata: &CodexResponsesMetadata,
        compression: Compression,
        use_responses_lite: bool,
    ) -> ApiResponsesOptions {
        ApiResponsesOptions {
            session_id: Some(self.client.responses_session_id(responses_metadata)),
            thread_id: Some(responses_metadata.thread_id.to_string()),
            session_source: Some(self.client.state.session_source.clone()),
            extra_headers: {
                let mut headers = build_responses_headers(
                    self.client.state.beta_features_header.as_deref(),
                    self.client.usage_attribution_policy,
                    Some(turn_state),
                );
                add_originator_header(&mut headers, self.client.state.originator.as_str());
                headers.extend(
                    self.client
                        .build_responses_compatibility_headers(responses_metadata),
                );
                if let Some(header_value) = self.client.generate_attestation_header_for().await {
                    headers.insert(X_OAI_ATTESTATION_HEADER, header_value);
                }
                add_responses_lite_header(&mut headers, use_responses_lite);
                headers
            },
            compression,
            tool_results: Vec::new(),
            turn_state: Some(Arc::clone(turn_state)),
        }
    }
}

impl ModelClientSession {
    pub(crate) fn turn_state_with_auth_owner(&self) -> (Option<String>, Option<AuthOwner>) {
        let owner = self.turn_state.owner.clone();
        let turn_state = owner
            .as_ref()
            .is_none_or(AuthOwner::is_current)
            .then(|| self.turn_state.token.get().cloned())
            .flatten();
        (turn_state, owner)
    }

    /// Checks whether the current request is an incremental extension of the previous request.
    /// We only reuse an incremental input delta when non-input request fields are unchanged and
    /// `input` extends or equals the previous known input. Server-returned output items
    /// are treated as part of the baseline so we do not resend them.
    fn get_incremental_items(
        &self,
        request: &ResponsesApiRequest,
        last_response: &LastResponse,
    ) -> std::result::Result<Vec<ResponseItem>, NonIncrementalReason> {
        let previous_request = self
            .websocket_session
            .last_request
            .as_ref()
            .ok_or(NonIncrementalReason::NoPreviousRequest)?;
        if let Some(reason) = responses_request_properties_mismatch(previous_request, request) {
            return Err(NonIncrementalReason::RequestPropertyChanged { reason });
        }

        let response_items = &last_response.items_added;
        let previous_items = previous_request.input.iter().chain(response_items);
        let mut current_items = request.input.iter();
        for previous in previous_items {
            let Some(current) = current_items.next() else {
                return Err(NonIncrementalReason::InputShortened {
                    previous: previous.item_type(),
                });
            };
            if !response_items_equal_ignoring_internal_metadata(previous, current) {
                return Err(NonIncrementalReason::InputMismatch {
                    previous: previous.item_type(),
                    current: current.item_type(),
                });
            }
        }
        Ok(current_items.cloned().collect())
    }

    fn get_last_response(&mut self) -> Option<LastResponse> {
        self.websocket_session
            .last_response_rx
            .take()
            .and_then(|mut receiver| match receiver.try_recv() {
                Ok(last_response) => Some(last_response),
                Err(TryRecvError::Closed) | Err(TryRecvError::Empty) => None,
            })
    }

    fn prepare_websocket_request(
        &mut self,
        request: &ResponsesApiRequest,
    ) -> std::result::Result<WebsocketContinuation, NonIncrementalReason> {
        let last_response = self
            .get_last_response()
            .ok_or(NonIncrementalReason::NoPreviousResponse)?;
        let items = self.get_incremental_items(request, &last_response)?;

        if last_response.response_id.is_empty() {
            return Err(NonIncrementalReason::NoPreviousResponseId);
        }

        Ok(WebsocketContinuation {
            response_id: last_response.response_id,
            items,
            from_untraced_warmup: self.websocket_session.last_response_from_untraced_warmup,
        })
    }

    /// Opportunistically preconnects a websocket for this turn-scoped client session.
    ///
    /// Returns whether a socket is ready for use. Runtime authentication can defer
    /// the handshake until the first request, and fallback can invalidate a socket
    /// while the handshake is in flight. This never sends prompt payloads.
    pub async fn preconnect_websocket(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<bool> {
        // Runtime admission belongs to the request that will use the connection.
        if self.client.state.provider.runtime_auth().is_some() {
            return Ok(false);
        }
        let provider = Arc::clone(&self.client.state.provider);
        let auth_manager = provider.auth_manager();
        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut provider_auth_recovery_attempted = false;
        let mut pending_retry = PendingUnauthorizedRetry::default();
        while self.is_websocket_generation_active() {
            let client_setup = self
                .client
                .current_client_setup(ClientRouting::Workspace)
                .await?;
            let auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                pending_retry,
            )
            .map_err(|error| provider.map_api_error(error))?;
            let responses_headers = self
                .client
                .responses_headers(client_setup.auth.as_ref(), &model_info.slug);
            let mut websocket_metadata = responses_metadata.clone();
            websocket_metadata.routing_hint = self.client.build_routing_hint_header(
                client_setup.auth.as_ref(),
                &responses_headers,
                &model_info.slug,
                model_info
                    .service_tier_for_request(service_tier.clone())
                    .as_deref(),
            );
            match self
                .websocket_connection(WebsocketConnectParams {
                    session_telemetry,
                    api_provider: client_setup.api_provider,
                    auth_revision: client_setup.auth_revision,
                    api_auth: client_setup.api_auth,
                    http_client_factory: client_setup.http_client_factory,
                    auth_owner: client_setup.auth_owner,
                    responses_metadata: &websocket_metadata,
                    auth_context,
                    request_route_telemetry: RequestRouteTelemetry::for_endpoint("/responses"),
                    responses_headers: &responses_headers,
                    runtime_id: client_setup.runtime_id,
                })
                .await
            {
                Ok(connection) => {
                    return Ok(connection.is_some() && self.is_websocket_generation_active());
                }
                Err(ApiError::Transport(unauthorized_transport))
                    if provider.is_recoverable_auth_error(&unauthorized_transport) =>
                {
                    if !self.is_websocket_generation_active() {
                        return Ok(false);
                    }
                    pending_retry = PendingUnauthorizedRetry::from_recovery(
                        handle_unauthorized(
                            unauthorized_transport,
                            &mut auth_recovery,
                            &mut provider_auth_recovery_attempted,
                            session_telemetry,
                            &provider,
                            self.client.event_sender.as_ref(),
                            responses_metadata.turn_id.as_deref(),
                        )
                        .await?,
                    );
                }
                Err(err) => return Err(provider.map_api_error(err)),
            }
        }
        Ok(false)
    }

    /// Returns no connection if fallback invalidated this session or the upgrade was rejected with 426.
    #[instrument(
        name = "model_client.websocket_connection",
        level = "info",
        skip_all,
        fields(
            provider = %self.client.state.provider.info().name,
            wire_api = %self.client.state.provider.info().wire_api,
            transport = "responses_websocket",
            api.path = "/responses",
            turn.has_metadata_header = params.responses_metadata.has_turn_metadata()
        )
    )]
    async fn websocket_connection(
        &mut self,
        params: WebsocketConnectParams<'_>,
    ) -> std::result::Result<Option<&ApiWebSocketConnection>, ApiError> {
        let WebsocketConnectParams {
            session_telemetry,
            api_provider,
            auth_revision,
            api_auth,
            http_client_factory,
            auth_owner,
            responses_metadata,
            auth_context,
            request_route_telemetry,
            responses_headers,
            runtime_id,
        } = params;
        let parent_routing_affinity = if is_guardian_reviewer(responses_headers) {
            responses_metadata.parent_routing_affinity.clone()
        } else {
            None
        };
        let connection_key = ResponsesConnectionKey::new(&api_provider, auth_revision);
        let reset_reason = match self.websocket_session.connection.as_ref() {
            Some(_)
                if self.websocket_session.responses_headers != *responses_headers
                    || self.websocket_session.connection_key.as_ref() != Some(&connection_key)
                    || self.websocket_session.runtime_id != runtime_id
                    || self.websocket_session.parent_routing_affinity
                        != parent_routing_affinity =>
            {
                Some("other")
            }
            Some(conn) if conn.is_closed().await => Some("connection_closed"),
            Some(_) | None => None,
        };
        let needs_new = self.websocket_session.connection.is_none() || reset_reason.is_some();
        // Resolving an external auth provider can change ownership during client setup.
        let stale_owner = auth_owner.as_ref().is_some_and(|owner| !owner.is_current());
        let owner_changed = self.websocket_session.auth_owner != auth_owner || stale_owner;
        // HTTP fallback may already have installed the new owner's routing token.
        if self.turn_state.owner != auth_owner || stale_owner {
            self.turn_state = ResponsesTurnState::new(auth_owner.clone(), /*token*/ None);
        }

        if needs_new || owner_changed {
            self.websocket_session.reset(if owner_changed {
                Some("other")
            } else {
                reset_reason
            });
            let reauth = self
                .websocket_session
                .last_connected_auth_revision
                .is_some_and(|previous| previous != auth_revision);
            let mut headers = self
                .client
                .build_websocket_headers(responses_metadata)
                .await;
            // Provider setup and attestation can outlast a cooldown. Only start an
            // upgrade for the active generation. An in-flight 426 still applies.
            if !self.is_websocket_generation_active() {
                return Ok(None);
            }
            headers.extend(responses_headers.clone());
            let provider_base_url = api_provider.base_url.clone();
            let result = self
                .client
                .connect_websocket(
                    session_telemetry,
                    api_provider,
                    api_auth,
                    &http_client_factory,
                    responses_metadata,
                    auth_context,
                    request_route_telemetry,
                    headers,
                    parent_routing_affinity.as_ref(),
                    reauth,
                )
                .await;
            let new_conn = match result {
                Ok(connection) => connection,
                Err(err) => {
                    if api_error_http_status(&err) != Some(StatusCode::UPGRADE_REQUIRED.as_u16()) {
                        return Err(err);
                    }
                    self.force_http_fallback(
                        HttpFallback::Session,
                        session_telemetry,
                        &self.client.state.provider.map_api_error(err),
                    );
                    return Ok(None);
                }
            };
            self.websocket_session.session_attribution_route_allowed = new_conn.uses_url_host()
                && allows_tls_websocket_session_attribution(&provider_base_url);
            self.websocket_session.connection = Some(new_conn);
            self.websocket_session.last_connected_auth_revision = Some(auth_revision);
            self.websocket_session.parent_routing_affinity = parent_routing_affinity;
            self.websocket_session.responses_headers = responses_headers.clone();
            self.websocket_session.runtime_id = runtime_id;
            self.websocket_session.auth_owner = auth_owner;
            self.websocket_session.connection_key = Some(connection_key);
            self.websocket_session
                .set_connection_reused(/*connection_reused*/ false);
        } else {
            self.websocket_session
                .set_connection_reused(/*connection_reused*/ true);
        }

        Ok(self.websocket_session.connection.as_ref())
    }
}

impl ResponsesHttpExecutor<'_> {
    fn responses_request_compression(&self, auth: Option<&CodexAuth>) -> Compression {
        if self.client.state.enable_request_compression
            && auth.is_some_and(CodexAuth::uses_codex_backend)
            && self.client.state.provider.info().is_openai()
        {
            Compression::Zstd
        } else {
            Compression::None
        }
    }

    /// Streams a turn via the OpenAI Responses API over HTTP.
    ///
    /// Handles reasoning summaries, verbosity, and the `text` controls used for output schemas.
    #[allow(clippy::too_many_arguments)]
    #[instrument(
        name = "model_client.stream_responses_api",
        level = "info",
        skip_all,
        fields(
            model = %model_info.slug,
            wire_api = %self.client.state.provider.info().wire_api,
            transport = "responses_http",
            http.method = "POST",
            api.path = tracing::field::Empty,
            turn.has_metadata_header = responses_metadata.has_turn_metadata()
        )
    )]
    pub(crate) async fn stream_responses_http(
        &self,
        turn_state: &mut ResponsesTurnState,
        expected_auth_owner: Option<AuthOwner>,
        event_sender: Option<&Sender<ProtocolEvent>>,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        sampling: SamplingOptions,
        responses_metadata: &CodexResponsesMetadata,
        inference_trace: &InferenceTraceContext,
    ) -> Result<OpenedModelResponse> {
        let auth_manager = self.client.state.provider.auth_manager();
        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut provider_auth_recovery_attempted = false;
        let mut pending_retry = PendingUnauthorizedRetry::default();
        loop {
            let client_setup = self
                .client
                .current_client_setup(ClientRouting::Workspace)
                .await?;
            if expected_auth_owner.as_ref().is_some_and(|owner| {
                Some(owner) != client_setup.auth_owner.as_ref() || !owner.is_current()
            }) {
                return Err(CodexErr::TurnAborted);
            }
            if turn_state.owner != client_setup.auth_owner {
                *turn_state =
                    ResponsesTurnState::new(client_setup.auth_owner.clone(), /*token*/ None);
            }
            let include_internal = self
                .client
                .state
                .provider
                .include_internal_metadata(&client_setup.api_provider);
            let responses_headers = self
                .client
                .responses_headers(client_setup.auth.as_ref(), &model_info.slug);
            let result_body_destination = sampling_result_destination(
                &client_setup,
                include_internal && self.client.captures_result_bodies(),
                &responses_headers,
            );
            tracing::Span::current().record("api.path", "/responses");
            let request_auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                pending_retry,
            )
            .map_err(|error| self.client.state.provider.map_api_error(error))?;
            let include_installation_id = request_auth_context.auth_header_attached;
            let (request_telemetry, sse_telemetry) = ModelClientSession::build_streaming_telemetry(
                session_telemetry,
                request_auth_context,
                RequestRouteTelemetry::for_endpoint("/responses"),
                self.client.state.auth_env_telemetry.clone(),
            );
            let compression = self.responses_request_compression(client_setup.auth.as_ref());
            let mut options = self
                .build_responses_options(
                    &turn_state.token,
                    responses_metadata,
                    compression,
                    model_info.use_responses_lite,
                )
                .await;

            let mut request = self.client.build_responses_request(
                prompt,
                model_info,
                sampling.reasoning_effort.clone(),
                sampling.reasoning_summary,
                sampling.service_tier.clone(),
                responses_metadata,
                include_internal,
            )?;
            if self.client.uses_codex_backend(client_setup.auth.as_ref()) {
                request.request_country = responses_metadata.request_country.clone();
            }
            self.client.set_guardian_metadata(
                &mut request.client_metadata,
                responses_metadata.parent_response_id.as_deref(),
                client_setup.auth.as_ref(),
                &responses_headers,
            );
            if is_guardian_reviewer(&responses_headers) {
                request.service_tier = None;
            }
            if let Some(header_value) = self.client.build_routing_hint_header(
                client_setup.auth.as_ref(),
                &responses_headers,
                &request.model,
                request.service_tier.as_deref(),
            ) {
                options
                    .extra_headers
                    .insert(X_CODEX_ROUTING_HINT_HEADER, header_value);
            }
            request.access_programs =
                self.client
                    .request_access_programs(prompt, &client_setup, Some(model_info))?;
            let history_ids = inference_trace.stripped_output_ids(&request.input);
            self.client
                .prepare_response_items_for_request(&mut request.input);
            if let Some(recorder) = &self.client.executed_tool_calls {
                recorder.scope_request_metadata(|| &mut request.input);
            }
            let request_session_telemetry =
                session_telemetry_for_request(session_telemetry, &request);
            options.extra_headers.extend(responses_headers);
            if include_installation_id {
                add_responses_installation_id(
                    &mut options.extra_headers,
                    &client_setup.api_provider,
                    responses_metadata,
                );
            }
            let thread_id = self.client.state.thread_id.to_string();
            let kind = codex_extension_api::ModelRequestKind::Generation;
            let contributors = &self.client.request_contributors;
            crate::model_request::check_budget(contributors, &thread_id, kind).await?;
            let (transport, preparation) = turn_state.http.for_request(&client_setup).await?;
            // Another turn may have exhausted the budget during blocking work.
            if preparation == TransportPreparation::Blocking {
                crate::model_request::check_budget(contributors, &thread_id, kind).await?;
            }
            // An account switch during transport preparation or the budget check requires fresh setup.
            if client_setup
                .auth_owner
                .as_ref()
                .is_some_and(|owner| !owner.is_current())
            {
                continue;
            }
            self.client.check_generation_start(responses_metadata)?;
            let interceptors = crate::model_request::prepare(
                &self.client.request_contributors,
                &thread_id,
                &model_info.slug,
                kind,
                &mut request.client_metadata,
            );
            cyber_fallback::mark_request(
                prompt.retry_route.as_deref(),
                client_setup.auth_owner.as_ref(),
                &request.model,
                request.access_programs,
                &mut request.client_metadata,
            )?;
            let inference_trace_attempt = inference_trace.start_attempt();
            inference_trace_attempt.add_request_headers(&mut options.extra_headers);
            if let Some(input) = tool_metadata::bounded_input(&request, &request.input) {
                if let Some(recorder) = &self.client.executed_tool_calls {
                    recorder.invalidate_wire_inventory_loss(&request.input, &input);
                }
                request.input = input;
            }
            let client = ApiResponsesClient::new(
                transport,
                with_default_stream_exclusions(client_setup.api_provider),
                client_setup.api_auth,
            )
            .with_telemetry(Some(request_telemetry), Some(sse_telemetry));
            options.tool_results = self.client.sampling_result_bodies(
                responses_metadata,
                result_body_destination.as_ref(),
                &request.input,
            );
            let http_completed = turn_state.http.start_request();
            let stream_result = client
                .stream_request_with_observer(request, options, |wire| {
                    inference_trace_attempt.record_started(
                        wire.clone(),
                        self.client
                            .prepared_prompt_for_trace(&inference_trace_attempt, prompt),
                        history_ids,
                        || Ok(None),
                    );
                })
                .await;

            match stream_result {
                Ok(stream) => {
                    return Ok(OpenedModelResponse {
                        stream,
                        wait_for_output: false,
                        telemetry: request_session_telemetry,
                        trace: inference_trace_attempt,
                        client: Arc::clone(&self.client.state),
                        interceptors,
                        continuation: None,
                        http_completed,
                    });
                }
                Err(ApiError::Transport(unauthorized_transport))
                    if self
                        .client
                        .state
                        .provider
                        .is_recoverable_auth_error(&unauthorized_transport) =>
                {
                    let response_debug_context =
                        extract_response_debug_context(&unauthorized_transport);
                    inference_trace_attempt.record_failed(
                        &unauthorized_transport,
                        response_debug_context.request_id.as_deref(),
                        /*output_items*/ &[],
                    );
                    pending_retry = PendingUnauthorizedRetry::from_recovery(
                        handle_unauthorized(
                            unauthorized_transport,
                            &mut auth_recovery,
                            &mut provider_auth_recovery_attempted,
                            session_telemetry,
                            &self.client.state.provider,
                            event_sender,
                            responses_metadata.turn_id.as_deref(),
                        )
                        .await?,
                    );
                    continue;
                }
                Err(err) => {
                    let response_debug_context =
                        extract_response_debug_context_from_api_error(&err);
                    let err = self.client.state.provider.map_api_error(err);
                    inference_trace_attempt.record_failed(
                        &err,
                        response_debug_context.request_id.as_deref(),
                        /*output_items*/ &[],
                    );
                    return Err(err);
                }
            }
        }
    }
}

impl ModelClientSession {
    /// Streams a turn via the Responses API over WebSocket transport.
    #[allow(clippy::too_many_arguments)]
    #[instrument(
        name = "model_client.stream_responses_websocket",
        level = "info",
        skip_all,
        fields(
            model = %model_info.slug,
            wire_api = %self.client.state.provider.info().wire_api,
            transport = "responses_websocket",
            api.path = tracing::field::Empty,
            turn.has_metadata_header = responses_metadata.has_turn_metadata(),
            websocket.warmup = warmup
        )
    )]
    async fn stream_responses_websocket(
        &mut self,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        sampling: SamplingOptions,
        responses_metadata: &CodexResponsesMetadata,
        warmup: bool,
        request_trace: Option<W3cTraceContext>,
        inference_trace: &InferenceTraceContext,
    ) -> Result<WebsocketStreamOutcome> {
        let after_prewarm = !warmup && self.websocket_session.last_response_from_untraced_warmup;
        let provider = Arc::clone(&self.client.state.provider);
        let auth_manager = provider.auth_manager();
        let thread_id = self.client.state.thread_id.to_string();
        let kind = if warmup {
            codex_extension_api::ModelRequestKind::Warmup
        } else {
            codex_extension_api::ModelRequestKind::Generation
        };

        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut provider_auth_recovery_attempted = false;
        let mut pending_retry = PendingUnauthorizedRetry::default();
        loop {
            crate::model_request::check_budget(&self.client.request_contributors, &thread_id, kind)
                .await?;
            let client_setup = self
                .client
                .current_client_setup(ClientRouting::Workspace)
                .await?;
            let include_internal = self
                .client
                .state
                .provider
                .include_internal_metadata(&client_setup.api_provider);
            let responses_headers = self
                .client
                .responses_headers(client_setup.auth.as_ref(), &model_info.slug);
            let result_body_destination = sampling_result_destination(
                &client_setup,
                include_internal && self.client.captures_result_bodies(),
                &responses_headers,
            );
            tracing::Span::current().record("api.path", "/responses");
            let request_auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                pending_retry,
            )
            .map_err(|error| self.client.state.provider.map_api_error(error))?;
            let mut request = self.client.build_responses_request_base(
                prompt,
                model_info,
                sampling.reasoning_effort.clone(),
                sampling.reasoning_summary,
                sampling.service_tier.clone(),
                responses_metadata,
                include_internal,
            )?;
            if self.client.uses_codex_backend(client_setup.auth.as_ref()) {
                request.request_country = responses_metadata.request_country.clone();
            }
            if is_guardian_reviewer(&responses_headers) {
                request.service_tier = None;
            }
            request.access_programs = self.client.request_access_programs(
                prompt,
                &client_setup,
                (!warmup).then_some(model_info),
            )?;
            let mut websocket_metadata = responses_metadata.clone();
            websocket_metadata.routing_hint = self.client.build_routing_hint_header(
                client_setup.auth.as_ref(),
                &responses_headers,
                &request.model,
                request.service_tier.as_deref(),
            );
            let request_session_telemetry = if warmup {
                // `generate=false` prewarm is connection setup, not an inference request.
                // Keep its initial snapshot even if the caller supplied turn metadata.
                websocket_metadata.workspace_updates = None;
                session_telemetry.clone()
            } else {
                session_telemetry_for_request(session_telemetry, &request)
            };
            match self
                .websocket_connection(WebsocketConnectParams {
                    session_telemetry,
                    api_provider: client_setup.api_provider,
                    auth_revision: client_setup.auth_revision,
                    api_auth: client_setup.api_auth,
                    http_client_factory: client_setup.http_client_factory,
                    auth_owner: client_setup.auth_owner,
                    runtime_id: client_setup.runtime_id,
                    responses_metadata: &websocket_metadata,
                    auth_context: request_auth_context,
                    request_route_telemetry: RequestRouteTelemetry::for_endpoint("/responses"),
                    responses_headers: &responses_headers,
                })
                .await
            {
                Ok(Some(_)) => {}
                Ok(None) => return Ok(WebsocketStreamOutcome::FallbackToHttp),
                Err(ApiError::Transport(unauthorized_transport))
                    if provider.is_recoverable_auth_error(&unauthorized_transport) =>
                {
                    if warmup && !self.is_websocket_generation_active() {
                        return Ok(WebsocketStreamOutcome::FallbackToHttp);
                    }
                    pending_retry = PendingUnauthorizedRetry::from_recovery(
                        handle_unauthorized(
                            unauthorized_transport,
                            &mut auth_recovery,
                            &mut provider_auth_recovery_attempted,
                            session_telemetry,
                            &provider,
                            self.client.event_sender.as_ref(),
                            responses_metadata.turn_id.as_deref(),
                        )
                        .await?,
                    );
                    continue;
                }
                Err(err) => return Err(provider.map_api_error(err)),
            }

            // The budget can be exhausted while the connection is being established.
            if !warmup && !self.client.request_contributors.is_empty() {
                crate::model_request::check_budget(
                    &self.client.request_contributors,
                    &thread_id,
                    kind,
                )
                .await?;
                // An account switch during the check requires fresh request setup and a new socket.
                if self
                    .websocket_session
                    .auth_owner
                    .as_ref()
                    .is_some_and(|owner| !owner.is_current())
                {
                    continue;
                }
            }

            // An upgrade or a reused connection can finish setup after startup was invalidated.
            if warmup && !self.is_websocket_generation_active() {
                return Ok(WebsocketStreamOutcome::FallbackToHttp);
            }

            // Pick up Git results published during connection setup without waiting.
            websocket_metadata.refresh_websocket_workspaces();
            let session_attribution_route_allowed =
                !warmup && self.websocket_session.session_attribution_route_allowed;
            let mut client_metadata = self.client.build_ws_client_metadata(
                &websocket_metadata,
                include_internal,
                model_info.use_responses_lite,
                session_attribution_route_allowed,
            );
            if let Some(turn_state) = self.turn_state.token.get() {
                client_metadata.insert(X_CODEX_TURN_STATE_HEADER.to_string(), turn_state.clone());
            }
            let (continuation, mode, reason, previous_item_type, current_item_type) =
                match self.prepare_websocket_request(&request) {
                    // Responses validates deferred tools against the current frame.
                    // A delta can omit the additional_tools item that permits replay.
                    Ok(_) if responses_metadata.guardian_replay_tool.is_some() => {
                        (None, "full", "guardian_replay", "none", "none")
                    }
                    Ok(continuation) => (
                        Some(continuation),
                        "incremental",
                        "incremental",
                        "none",
                        "none",
                    ),
                    Err(failure) => {
                        let reason = self
                            .websocket_session
                            .continuation_reset_reason
                            .take()
                            .unwrap_or(if self.websocket_session.last_request.is_some() {
                                failure.as_str()
                            } else if self.client.restored_history {
                                "restored_history"
                            } else {
                                "no_previous_request"
                            });
                        let (previous_item_type, current_item_type) = failure.item_types();
                        trace!(
                            reason,
                            previous_item_type, current_item_type, "non-incremental request"
                        );
                        (None, "full", reason, previous_item_type, current_item_type)
                    }
                };
            let previous_response_id_from_untraced_warmup = continuation
                .as_ref()
                .is_some_and(|c| c.from_untraced_warmup);
            let inference_trace_attempt = if warmup {
                // Prewarm sends `generate=false`; it is connection setup, not a
                // model inference attempt that should appear in rollout traces.
                InferenceTraceAttempt::disabled()
            } else {
                inference_trace.start_attempt()
            };
            let (previous_response_id, mut incremental_items) = match continuation {
                Some(continuation) => (Some(continuation.response_id), Some(continuation.items)),
                None => (None, None),
            };
            // The full context captured after a warmup already carries the original IDs.
            let history_ids = if previous_response_id_from_untraced_warmup {
                Vec::new()
            } else {
                inference_trace
                    .stripped_output_ids(incremental_items.as_deref().unwrap_or(&request.input))
            };
            let original_item_ids = if let Some(incremental_items) = &mut incremental_items {
                self.client
                    .prepare_response_items_for_request(incremental_items);
                None
            } else {
                let original_item_ids = request
                    .input
                    .iter()
                    .map(|item| item.id().cloned())
                    .collect::<Vec<_>>();
                self.client
                    .prepare_response_items_for_request(&mut request.input);
                Some(original_item_ids)
            };
            let mut original_metadata = Vec::new();
            if let Some(recorder) = &self.client.executed_tool_calls {
                if let Some(items) = &mut incremental_items {
                    recorder.scope_request_metadata(|| items);
                }
                // A continuation from a warmup also records the full context for rollout replay.
                if incremental_items.is_none() || previous_response_id_from_untraced_warmup {
                    original_metadata =
                        recorder.scope_request_metadata_for_reuse(&mut request.input);
                }
            }
            let mut request = Arc::new(request);
            let mut ws_payload = ResponseCreateWsRequest {
                previous_response_id,
                input: incremental_items.as_deref().unwrap_or(&request.input),
                generate: if warmup { Some(false) } else { None },
                client_metadata: response_create_client_metadata(
                    Some(client_metadata),
                    request_trace.as_ref(),
                ),
                ..ResponseCreateWsRequest::from(request.as_ref())
            };
            self.client.set_guardian_metadata(
                &mut ws_payload.client_metadata,
                responses_metadata.parent_response_id.as_deref(),
                client_setup.auth.as_ref(),
                &responses_headers,
            );
            if !warmup {
                self.client.check_generation_start(responses_metadata)?;
            }
            let interceptors = crate::model_request::prepare(
                &self.client.request_contributors,
                &thread_id,
                &model_info.slug,
                kind,
                &mut ws_payload.client_metadata,
            );
            cyber_fallback::mark_request(
                prompt.retry_route.as_deref(),
                self.websocket_session.auth_owner.as_ref(),
                ws_payload.model,
                ws_payload.access_programs,
                &mut ws_payload.client_metadata,
            )?;
            let mut ws_request = ResponsesWsRequest::ResponseCreate(ws_payload);
            stamp_ws_stream_request_start_ms(&mut ws_request);
            let ResponsesWsRequest::ResponseCreate(payload) = &ws_request;
            let bounded_input = tool_metadata::bounded_input(&ws_request, payload.input);
            if let Some(input) = bounded_input.as_deref() {
                if let Some(recorder) = &self.client.executed_tool_calls {
                    recorder.invalidate_wire_inventory_loss(payload.input, input);
                }
                let ResponsesWsRequest::ResponseCreate(payload) = &mut ws_request;
                payload.input = input;
            }
            // A generate=false warmup can send [A]. An inference that reuses it sends
            // only [B] (or []) with previous_response_id pointing to the warmup.
            // Replay has no inference row for that ID. Keep the delta as sent and
            // supply the full provider-formatted input so replay can recover A.
            let warmup_request =
                previous_response_id_from_untraced_warmup.then(|| Arc::clone(&request));

            let websocket_connection =
                self.websocket_session.connection.as_ref().ok_or_else(|| {
                    self.client.state.provider.map_api_error(ApiError::Stream(
                        "websocket connection is unavailable".to_string(),
                    ))
                })?;
            request_session_telemetry.counter(
                WEBSOCKET_CONTINUATION_COUNT_METRIC,
                /*inc*/ 1,
                &[
                    ("mode", mode),
                    ("reason", reason),
                    ("previous_item_type", previous_item_type),
                    ("current_item_type", current_item_type),
                    ("phase", if warmup { "warmup" } else { "generation" }),
                    (
                        "after_prewarm",
                        if after_prewarm { "true" } else { "false" },
                    ),
                ],
            );
            // Prewarm selects the inference route but never carries private result bodies.
            let result_body_destination = if warmup {
                None
            } else {
                result_body_destination
            };
            let ResponsesWsRequest::ResponseCreate(payload) = &mut ws_request;
            payload.tool_results = self.client.sampling_result_bodies(
                responses_metadata,
                result_body_destination.as_ref(),
                payload.input,
            );
            let stream_result = websocket_connection
                .stream_request_with_observer(
                    ws_request,
                    self.websocket_session.connection_reused(),
                    Some(Arc::clone(&self.turn_state.token)),
                    |wire| {
                        inference_trace_attempt.record_started(
                            wire.clone(),
                            self.client
                                .prepared_prompt_for_trace(&inference_trace_attempt, prompt),
                            history_ids,
                            move || {
                                #[derive(serde::Serialize)]
                                struct WarmupContext<'a> {
                                    input: &'a [ResponseItem],
                                }
                                warmup_request
                                    .map(|r| serde_json::to_vec(&WarmupContext { input: &r.input }))
                                    .transpose()
                            },
                        )
                    },
                )
                .await;
            if let Some(original_item_ids) = original_item_ids {
                for (item, original_item_id) in Arc::make_mut(&mut request)
                    .input
                    .iter_mut()
                    .zip(original_item_ids)
                {
                    item.set_id(original_item_id);
                }
            }
            if !original_metadata.is_empty() {
                ExecutedToolCalls::restore_request_metadata(
                    &mut Arc::make_mut(&mut request).input,
                    original_metadata,
                );
            }
            self.websocket_session.last_request = Some(request);
            self.websocket_session.last_response_from_untraced_warmup = warmup;
            let stream_result = stream_result.map_err(|err| {
                let response_debug_context = extract_response_debug_context_from_api_error(&err);
                let err = self.client.state.provider.map_api_error(err);
                inference_trace_attempt.record_failed(
                    &err,
                    response_debug_context.request_id.as_deref(),
                    /*output_items*/ &[],
                );
                err
            })?;
            let (last_response_tx, last_response_rx) = oneshot::channel();
            let stream = OpenedModelResponse {
                stream: stream_result,
                wait_for_output: false,
                telemetry: request_session_telemetry,
                trace: inference_trace_attempt,
                client: Arc::clone(&self.client.state),
                interceptors,
                continuation: Some(last_response_tx),
                http_completed: None,
            };
            self.websocket_session.last_response_rx = Some(last_response_rx);
            return Ok(WebsocketStreamOutcome::Stream(Box::new(stream)));
        }
    }

    /// Builds request and SSE telemetry for streaming API calls.
    fn build_streaming_telemetry(
        session_telemetry: &SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> (Arc<dyn RequestTelemetry>, Arc<dyn SseTelemetry>) {
        let telemetry = Arc::new(ApiTelemetry::new(
            session_telemetry.clone(),
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
        ));
        let request_telemetry: Arc<dyn RequestTelemetry> = telemetry.clone();
        let sse_telemetry: Arc<dyn SseTelemetry> = telemetry;
        (request_telemetry, sse_telemetry)
    }

    /// Builds telemetry for the Responses API WebSocket transport.
    fn build_websocket_telemetry(
        session_telemetry: &SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Arc<dyn WebsocketTelemetry> {
        let telemetry = Arc::new(ApiTelemetry::new(
            session_telemetry.clone(),
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
        ));
        let websocket_telemetry: Arc<dyn WebsocketTelemetry> = telemetry;
        websocket_telemetry
    }

    /// Whether a previous request prepared a connection that is not known to be closed.
    /// The next request still validates provider, auth, and headers before reuse.
    pub(crate) async fn is_websocket_prewarmed(&self) -> bool {
        if self.websocket_session.last_request.is_some()
            && let Some(connection) = self.websocket_session.connection.as_ref()
            && self.is_websocket_generation_active()
        {
            !connection.is_closed().await
        } else {
            false
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn prewarm_websocket(
        &mut self,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<()> {
        // Tool discovery can outlast fallback even when the eager handshake succeeded.
        if self.is_websocket_prewarmed().await || !self.is_websocket_generation_active() {
            return Ok(());
        }

        let disabled_trace = InferenceTraceContext::disabled();
        match self
            .stream_responses_websocket(
                prompt,
                model_info,
                session_telemetry,
                SamplingOptions {
                    reasoning_effort: effort,
                    reasoning_summary: summary,
                    service_tier,
                },
                responses_metadata,
                /*warmup*/ true,
                current_span_w3c_trace_context(),
                &disabled_trace,
            )
            .await
        {
            Ok(WebsocketStreamOutcome::Stream(opened)) => {
                let mut stream = (*opened).into_raw_stream()?;
                // Wait for the v2 warmup request to complete before sending the first turn request.
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(ResponseEvent::Completed { .. }) => break,
                        Err(err) if err.requires_http_fallback() => {
                            self.try_switch_fallback_transport(session_telemetry, &err);
                            break;
                        }
                        Err(err) => return Err(err),
                        _ => {}
                    }
                }
                Ok(())
            }
            Ok(WebsocketStreamOutcome::FallbackToHttp) => Ok(()),
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Streams a single model request within the current turn.
    ///
    /// The caller is responsible for passing per-turn settings explicitly (model selection,
    /// reasoning settings, telemetry context, and turn metadata). This method will prefer the
    /// Responses WebSocket transport when the provider supports it and it remains healthy, and will
    /// fall back to the HTTP Responses API transport otherwise. The trace context may be enabled or
    /// disabled, but is always explicit so transport paths do not need separate trace/no-trace
    /// branches.
    pub async fn stream(
        &mut self,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        inference_trace: &InferenceTraceContext,
    ) -> Result<ResponseStream> {
        self.open_model_response(
            prompt,
            model_info,
            session_telemetry,
            SamplingOptions {
                reasoning_effort: effort,
                reasoning_summary: summary,
                service_tier,
            },
            responses_metadata,
            inference_trace,
        )
        .await?
        .into_raw_stream()
    }

    pub(crate) async fn open_model_response(
        &mut self,
        prompt: &Arc<Prompt>,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        sampling: SamplingOptions,
        responses_metadata: &CodexResponsesMetadata,
        inference_trace: &InferenceTraceContext,
    ) -> Result<OpenedModelResponse> {
        let wire_api = self.client.state.provider.info().wire_api;
        match wire_api {
            WireApi::Responses => {
                if let Some(generation) = self.client.active_websocket_generation() {
                    if self.websocket_generation != generation {
                        self.websocket_session.reset(Some("other"));
                        self.websocket_generation = generation;
                    }
                    let request_trace = current_span_w3c_trace_context();
                    match self
                        .stream_responses_websocket(
                            prompt,
                            model_info,
                            session_telemetry,
                            sampling.clone(),
                            responses_metadata,
                            /*warmup*/ false,
                            request_trace,
                            inference_trace,
                        )
                        .await?
                    {
                        WebsocketStreamOutcome::Stream(stream) => return Ok(*stream),
                        WebsocketStreamOutcome::FallbackToHttp => {}
                    }
                }

                ResponsesHttpExecutor::new(&self.client)
                    .stream_responses_http(
                        &mut self.turn_state,
                        /*expected_auth_owner*/ None,
                        self.client.event_sender.as_ref(),
                        prompt,
                        model_info,
                        session_telemetry,
                        sampling,
                        responses_metadata,
                        inference_trace,
                    )
                    .await
            }
        }
    }

    fn force_http_fallback(
        &self,
        fallback: HttpFallback,
        session_telemetry: &SessionTelemetry,
        err: &CodexErr,
    ) -> bool {
        if !self.client.state.provider.info().supports_websockets {
            return false;
        }
        let activated = {
            let mut state = self.client.websocket_state();
            // A late upgrade rejection always wins. Old prewarm failures and HTTP
            // retries cannot start a new cooldown or extend an existing one.
            if matches!(fallback, HttpFallback::Until(_))
                && !state.is_current(self.websocket_generation)
            {
                return false;
            }
            state.cached = WebsocketSession::default();
            state.fallback.replace(fallback).is_none()
        };
        if activated {
            let reason: &'static str = CodexErrKind::from(err).into();
            let http_status_code = err.http_status_code_value();
            warn!(reason, http_status_code, "falling back to HTTP");
            let status = http_status_code.map(|code| code.to_string());
            session_telemetry.counter(
                "codex.transport.fallback_to_http",
                /*inc*/ 1,
                &[
                    ("from_wire_api", "responses_websocket"),
                    ("reason", reason),
                    ("http_status_code", status.as_deref().unwrap_or("none")),
                ],
            );
        }
        activated
    }

    /// Temporarily switches to HTTP after a stream failure or an oversized request.
    ///
    /// Returns `true` only when this attempt activated fallback.
    pub(crate) fn try_switch_fallback_transport(
        &mut self,
        session_telemetry: &SessionTelemetry,
        err: &CodexErr,
    ) -> bool {
        let cooldown = TokioInstant::now() + WEBSOCKET_FALLBACK_COOLDOWN;
        let deadline = err
            .retry_after()
            .map_or(cooldown, |advice| cooldown.max(advice.deadline()));
        self.websocket_session.reset(Some("other"));
        self.force_http_fallback(HttpFallback::Until(deadline), session_telemetry, err)
    }
}

/// Stamp a ResponsesWsRequest with the current time.
///
/// Meant to be called just before sending the request over the socket, to capture realistic
/// transport timing.
fn stamp_ws_stream_request_start_ms(request: &mut ResponsesWsRequest<'_>) {
    let ResponsesWsRequest::ResponseCreate(payload) = request;
    payload
        .client_metadata
        .get_or_insert_with(HashMap::new)
        .insert(
            X_CODEX_WS_STREAM_REQUEST_START_MS_CLIENT_METADATA_KEY.to_string(),
            crate::turn_timing::now_unix_timestamp_ms().to_string(),
        );
}

pub(crate) fn guardian_replay_tools<'a>(
    declaration: &codex_tools::ResponsesApiNamespace,
    input: impl Iterator<Item = &'a ResponseItem> + Clone,
) -> serde_json::Result<codex_api::ResponsesApiTools> {
    let mut namespace = declaration.clone();
    namespace.tools.retain(|entry| {
        let codex_tools::ResponsesApiNamespaceTool::Function(tool) = entry else {
            return false;
        };
        input.clone().any(|item| {
            matches!(item,
                ResponseItem::FunctionCall { namespace: Some(ns), name, .. }
                    if ns == &namespace.name && name == &tool.name
            )
        })
    });
    let deferred = codex_tools::deferred_namespace(namespace);
    create_tools_raw_json_for_responses_api(&[ToolSpec::Namespace(deferred)]).map(Into::into)
}

fn is_guardian_reviewer(responses_headers: &ApiHeaderMap) -> bool {
    responses_headers
        .get("x-codex-guardian")
        .is_some_and(|value| value == "reviewer")
}

fn add_responses_installation_id(
    headers: &mut ApiHeaderMap,
    provider: &ApiProvider,
    metadata: &CodexResponsesMetadata,
) {
    let destination = provider.url_for_path(RESPONSES_PATH);
    let trusted = url::Url::parse(&destination).is_ok_and(|mut url| {
        if url.scheme() == "wss" {
            let _ = url.set_scheme("https");
        }
        url.fragment().is_none() && codex_http_client::is_openai_api_url(url.as_str())
    });
    if trusted
        && !metadata.installation_id.is_empty()
        && let Ok(mut value) = HeaderValue::from_str(&metadata.installation_id)
    {
        value.set_sensitive(true);
        headers.insert(X_CODEX_INSTALLATION_ID_HEADER, value);
    }
}

/// Builds the extra headers attached to Responses API requests.
///
/// These headers implement Codex-specific conventions:
///
/// - `x-codex-beta-features`: comma-separated beta feature keys enabled for the session.
/// - `x-codex-turn-state`: sticky routing token captured earlier in the turn.
/// - `x-codex-exclude`: response fields the client can omit from the stream.
fn build_responses_headers(
    beta_features_header: Option<&str>,
    usage_attribution_policy: UsageAttributionPolicy,
    turn_state: Option<&Arc<OnceLock<String>>>,
) -> ApiHeaderMap {
    let mut headers = ApiHeaderMap::new();
    let exclusions = match usage_attribution_policy {
        UsageAttributionPolicy::Exclude => "tools,usage.attribution",
        UsageAttributionPolicy::Retain => "tools",
    };
    headers.insert("x-codex-exclude", HeaderValue::from_static(exclusions));
    if let Some(value) = beta_features_header
        && !value.is_empty()
        && let Ok(header_value) = HeaderValue::from_str(value)
    {
        headers.insert("x-codex-beta-features", header_value);
    }
    if let Some(turn_state) = turn_state
        && let Some(state) = turn_state.get()
        && let Ok(header_value) = HeaderValue::from_str(state)
    {
        headers.insert(X_CODEX_TURN_STATE_HEADER, header_value);
    }
    headers
}

/// Apply Responses stream defaults after resolving provider headers so explicit exclusions win.
fn with_default_stream_exclusions(mut provider: ApiProvider) -> ApiProvider {
    // Text and custom tool input deltas don't need sequence numbers.
    // Reasoning replay only needs the ciphertext on the finished item.
    // Negotiate separately so older servers still recognize x-codex-exclude.
    provider
        .headers
        .entry("x-codex-exclude-stream-fields")
        .or_insert(HeaderValue::from_static(
            "delta.sequence_number,reasoning.added.encrypted_content",
        ));
    provider
}

fn add_responses_lite_header(headers: &mut ApiHeaderMap, use_responses_lite: bool) {
    if use_responses_lite {
        headers.insert(
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
            HeaderValue::from_static("true"),
        );
    }
}

const RESPONSE_STREAM_CHANNEL_CAPACITY: usize = 1600;
const STREAM_DROPPED_REASON: &str = "response stream dropped before provider terminal event";

/// The transport has opened the provider stream. Its caller now chooses whether
/// a synchronous post-hook must finish before Core can use the response.
pub(crate) struct OpenedModelResponse {
    stream: codex_api::ResponseStream,
    /// Defer provisional events until this attempt has output to publish.
    pub(crate) wait_for_output: bool,
    telemetry: SessionTelemetry,
    trace: InferenceTraceAttempt,
    client: Arc<ModelClientState>,
    interceptors: Vec<Box<dyn codex_extension_api::ModelResponseInterceptor>>,
    continuation: Option<oneshot::Sender<LastResponse>>,
    http_completed: Option<oneshot::Sender<()>>,
}

impl OpenedModelResponse {
    fn into_raw_stream(self) -> Result<ResponseStream> {
        self.deliver(
            &mut None, /*sampling_turn*/ None, /*settlement*/ None,
        )
        .map(ResponseStream)
    }

    pub(crate) fn deliver(
        mut self,
        attempt: &mut Option<crate::hook_runtime::sampling::SamplingAttempt>,
        sampling_turn: Option<Arc<TurnContext>>,
        settlement: Option<(Arc<crate::session::session::Session>, Arc<TurnContext>)>,
    ) -> Result<SamplingStream> {
        let delivery = ResponseDelivery::new(attempt, settlement, self.wait_for_output);
        let routing_affinity = self.stream.routing_affinity.take();
        let request_id = self.stream.upstream_request_id.take();
        let interrupt = self.stream.interrupt.take();
        // A response interceptor can hold even the first token until completion. Measure
        // ordinary turn TTFT on the decoded provider stream, before any such wait.
        let provider_stream = if let Some(turn) = sampling_turn {
            futures::stream::unfold((self.stream, turn), |(mut stream, turn)| async move {
                let event = stream.next().await?;
                if let Ok(event) = &event {
                    crate::turn_timing::record_turn_ttft_metric(&turn, event).await;
                }
                Some((event, (stream, turn)))
            })
            .boxed()
        } else {
            self.stream.boxed()
        };
        // Interceptors can replace events. Only the provider can confirm completion.
        let provider_stream = if let Some(tx) = self.http_completed {
            let mut completed = Some(tx);
            provider_stream
                .inspect(move |event| {
                    if matches!(event, Ok(ResponseEvent::Completed { .. }))
                        && let Some(tx) = completed.take()
                    {
                        let _ = tx.send(());
                    }
                })
                .boxed()
        } else {
            provider_stream
        };
        let events = crate::model_request::intercept_stream(provider_stream, self.interceptors);
        let mut stream = map_response_events(
            request_id,
            events,
            self.telemetry,
            self.trace,
            &self.client,
            self.continuation,
            delivery,
        );
        stream.interrupt = interrupt;
        stream.routing_affinity = routing_affinity;
        Ok(stream)
    }
}

fn map_response_events<S>(
    upstream_request_id: Option<String>,
    api_stream: S,
    session_telemetry: SessionTelemetry,
    inference_trace_attempt: InferenceTraceAttempt,
    client: &ModelClientState,
    mut last_response_tx: Option<oneshot::Sender<LastResponse>>,
    mut delivery: ResponseDelivery,
) -> SamplingStream
where
    S: futures::Stream<Item = std::result::Result<ResponseEvent, ApiError>>
        + Unpin
        + Send
        + 'static,
{
    let (tx_event, rx_event) = mpsc::channel(RESPONSE_STREAM_CHANNEL_CAPACITY);
    let consumer_dropped = CancellationToken::new();
    let consumer_dropped_for_stream = consumer_dropped.clone();
    let settlement_started = Arc::clone(&delivery.settlement_started);
    let provider = Arc::clone(&client.provider);
    let context_ids = client.context_ids.clone();
    let request_id = upstream_request_id.clone();

    tokio::spawn(async move {
        let mut logged_error = false;
        let collect_output_items =
            last_response_tx.is_some() || inference_trace_attempt.needs_output_items();
        let mut items_added: Vec<ResponseItem> = Vec::new();
        let mut active_item_id: Option<ResponseItemId> = None;
        let (request_start, mut ttft_ms) = (Instant::now(), None);
        let mut api_stream = api_stream;
        let upstream_request_id = upstream_request_id.as_deref();
        if let Some(upstream_request_id) = upstream_request_id {
            feedback_tags!(last_model_request_id = upstream_request_id);
        }
        loop {
            let event = tokio::select! {
                biased;
                _ = consumer_dropped.cancelled() => {
                    inference_trace_attempt.record_cancelled(
                        STREAM_DROPPED_REASON,
                        upstream_request_id,
                        &items_added,
                    );
                    return;
                }
                event = api_stream.next() => event,
            };
            let Some(event) = event else {
                break;
            };
            let overflow = delivery.would_overflow(&event);
            let event = if overflow {
                Err(ApiError::Stream(
                    "sampling response exceeded event buffer limit".to_owned(),
                ))
            } else {
                event
            };
            let event = match event {
                Ok(ResponseEvent::OutputItemDone(mut item)) => {
                    // Assign IDs after interceptors, which may replace provider items.
                    // Reuse the added event's ID so tracing and the harness agree.
                    if item.id().is_none_or(|id| id.is_empty()) {
                        item.set_id(
                            active_item_id.take().or_else(|| {
                                item.id_prefix().map(|kind| context_ids.next_item(kind))
                            }),
                        );
                    }
                    active_item_id = None;
                    if collect_output_items {
                        items_added.push(item.clone());
                    }
                    Ok(ResponseEvent::OutputItemDone(item))
                }
                Ok(ResponseEvent::Completed {
                    interrupted,
                    response_id,
                    cyber_access_program,
                    token_usage,
                    usage_metadata,
                    reasoning_removals,
                    end_turn,
                    engine_timing,
                }) => {
                    feedback_tags!(last_model_response_id = &response_id);
                    if let Some(usage) = &token_usage {
                        session_telemetry.sse_event_completed(usage, ttft_ms);
                    }
                    inference_trace_attempt.record_completed(
                        &response_id,
                        upstream_request_id,
                        &token_usage,
                        &items_added,
                    );
                    if let Some(sender) = last_response_tx.take() {
                        let _ = sender.send(LastResponse {
                            response_id: response_id.clone(),
                            items_added,
                        });
                    }
                    items_added = Vec::new();
                    Ok(ResponseEvent::Completed {
                        interrupted,
                        response_id,
                        cyber_access_program,
                        token_usage,
                        usage_metadata,
                        reasoning_removals,
                        end_turn,
                        engine_timing,
                    })
                }
                Ok(mut event) => {
                    if let ResponseEvent::OutputItemAdded(item) = &mut event {
                        if item.id().is_none_or(|id| id.is_empty()) {
                            item.set_id(item.id_prefix().map(|kind| context_ids.next_item(kind)));
                        }
                        active_item_id = item.id().cloned();
                    }
                    if matches!(&event, ResponseEvent::OutputItemAdded(_)) && ttft_ms.is_none() {
                        ttft_ms = Some(
                            i64::try_from(request_start.elapsed().as_millis()).unwrap_or(i64::MAX),
                        );
                    }
                    Ok(event)
                }
                Err(err) => {
                    let response_debug_context =
                        extract_response_debug_context_from_api_error(&err);
                    let upstream_request_id =
                        upstream_request_id.or(response_debug_context.request_id.as_deref());
                    if let Some(upstream_request_id) = upstream_request_id {
                        feedback_tags!(last_model_request_id = upstream_request_id);
                    }
                    let mapped = provider.map_api_error(err);
                    // Terminal response output is trace evidence. Only streamed done items
                    // belong to the continuation cache or reach tool dispatch.
                    let completed_item_count = items_added.len();
                    if inference_trace_attempt.needs_output_items()
                        && let CodexErrorDetails::ResponseIncomplete(incomplete) = mapped.details()
                    {
                        for raw in &incomplete.partial_output {
                            // Other discards unknown payloads and cannot be replayed as a trace item.
                            if let Ok(item) = ResponseItem::deserialize(raw)
                                && !matches!(item, ResponseItem::Other)
                                && !item.id().is_some_and(|id| {
                                    items_added.iter().any(|seen| seen.id() == Some(id))
                                })
                            {
                                items_added.push(item);
                            }
                        }
                    }
                    inference_trace_attempt.record_failed(
                        &mapped,
                        upstream_request_id,
                        &items_added,
                    );
                    items_added.truncate(completed_item_count);
                    if !logged_error {
                        session_telemetry.see_event_completed_failed(&mapped);
                        logged_error = true;
                    }
                    Err(mapped)
                }
            };
            let terminal = matches!(&event, Ok(ResponseEvent::Completed { .. }) | Err(_));
            if !delivery.send_or_hold(event, &tx_event).await {
                if !terminal {
                    inference_trace_attempt.record_cancelled(
                        STREAM_DROPPED_REASON,
                        upstream_request_id,
                        &items_added,
                    );
                }
                return;
            }
            if overflow {
                return;
            }
        }
        inference_trace_attempt.record_failed(
            "stream closed before response.completed",
            upstream_request_id,
            &items_added,
        );
        delivery.finish_eof(&tx_event).await;
    });

    SamplingStream {
        upstream_request_id: request_id,
        routing_affinity: None,
        rx_event,
        interrupt: None,
        consumer_dropped: consumer_dropped_for_stream,
        settlement_started,
    }
}

/// Handles a 401 response by optionally refreshing ChatGPT tokens once.
///
/// When refresh succeeds, the caller should retry the API call; otherwise
/// the mapped `CodexErr` is returned to the caller.
#[derive(Clone, Copy, Debug)]
struct UnauthorizedRecoveryExecution {
    mode: &'static str,
    phase: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
struct PendingUnauthorizedRetry {
    retry_after_unauthorized: bool,
    recovery_mode: Option<&'static str>,
    recovery_phase: Option<&'static str>,
}

impl PendingUnauthorizedRetry {
    fn from_recovery(recovery: UnauthorizedRecoveryExecution) -> Self {
        Self {
            retry_after_unauthorized: true,
            recovery_mode: Some(recovery.mode),
            recovery_phase: Some(recovery.phase),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AuthRequestTelemetryContext {
    auth_mode: Option<&'static str>,
    auth_header_attached: bool,
    auth_header_name: Option<&'static str>,
    agent_identity_telemetry: Option<AgentIdentityTelemetry>,
    retry_after_unauthorized: bool,
    recovery_mode: Option<&'static str>,
    recovery_phase: Option<&'static str>,
}

impl AuthRequestTelemetryContext {
    fn new(
        auth_mode: Option<AuthMode>,
        api_auth: &dyn AuthProvider,
        agent_identity_telemetry: Option<AgentIdentityTelemetry>,
        retry: PendingUnauthorizedRetry,
    ) -> std::result::Result<Self, ApiError> {
        let auth_telemetry = auth_header_telemetry(api_auth)?;
        Ok(Self {
            auth_mode: auth_mode.map(|mode| match mode {
                AuthMode::ApiKey | AuthMode::BedrockApiKey | AuthMode::BedrockAccessKeys => {
                    "ApiKey"
                }
                AuthMode::Chatgpt
                | AuthMode::ChatgptAuthTokens
                | AuthMode::Headers
                | AuthMode::AgentIdentity
                | AuthMode::PersonalAccessToken => "Chatgpt",
            }),
            auth_header_attached: auth_telemetry.attached,
            auth_header_name: auth_telemetry.name,
            agent_identity_telemetry,
            retry_after_unauthorized: retry.retry_after_unauthorized,
            recovery_mode: retry.recovery_mode,
            recovery_phase: retry.recovery_phase,
        })
    }

    fn agent_identity_telemetry(&self) -> Option<&AgentIdentityTelemetry> {
        self.agent_identity_telemetry.as_ref()
    }
}

struct WebsocketConnectParams<'a> {
    runtime_id: Option<String>,
    session_telemetry: &'a SessionTelemetry,
    api_provider: codex_api::Provider,
    auth_revision: Option<u64>,
    api_auth: SharedAuthProvider,
    http_client_factory: HttpClientFactory,
    auth_owner: Option<AuthOwner>,
    responses_metadata: &'a CodexResponsesMetadata,
    auth_context: AuthRequestTelemetryContext,
    request_route_telemetry: RequestRouteTelemetry,
    responses_headers: &'a ApiHeaderMap,
}

fn emit_auth_recovery_event(
    event_sender: Option<&Sender<ProtocolEvent>>,
    turn_id: Option<&str>,
    provider: &SharedModelProvider,
    message: &str,
    event: fn(AuthRecoveryEvent) -> EventMsg,
) {
    if let (Some(sender), Some(turn_id)) = (event_sender, turn_id) {
        let _ = sender.try_send(ProtocolEvent {
            id: turn_id.to_string(),
            msg: event(AuthRecoveryEvent {
                provider: provider.info().name.clone(),
                message: message.to_string(),
            }),
        });
    }
}

async fn handle_unauthorized(
    transport: TransportError,
    auth_recovery: &mut Option<UnauthorizedRecovery>,
    provider_auth_recovery_attempted: &mut bool,
    session_telemetry: &SessionTelemetry,
    provider: &SharedModelProvider,
    event_sender: Option<&Sender<ProtocolEvent>>,
    turn_id: Option<&str>,
) -> Result<UnauthorizedRecoveryExecution> {
    let debug = extract_response_debug_context(&transport);
    if !*provider_auth_recovery_attempted {
        *provider_auth_recovery_attempted = true;
        let messages = provider.auth_recovery_messages();
        if let Some(messages) = messages {
            emit_auth_recovery_event(
                event_sender,
                turn_id,
                provider,
                messages.started,
                EventMsg::AuthRecoveryStarted,
            );
        }
        match provider.recover_from_unauthorized().await {
            Ok(ProviderUnauthorizedRecovery::Recovered) => {
                if let Some(messages) = messages {
                    emit_auth_recovery_event(
                        event_sender,
                        turn_id,
                        provider,
                        messages.succeeded,
                        EventMsg::AuthRecoveryCompleted,
                    );
                }
                return Ok(UnauthorizedRecoveryExecution {
                    mode: "provider",
                    phase: "provider_refresh",
                });
            }
            Ok(ProviderUnauthorizedRecovery::NotConfigured) => {}
            Err(error) => {
                let original = provider.map_api_error(ApiError::Transport(transport));
                warn!(
                    error = %error,
                    original_error = %original,
                    "provider authentication recovery failed"
                );
                return Err(if error.retry_delay(/*retry_count*/ 1).is_some() {
                    original
                } else {
                    error
                });
            }
        }
    }

    if let Some(recovery) = auth_recovery
        && recovery.has_next()
    {
        let mode = recovery.mode_name();
        let phase = recovery.step_name();
        return match recovery.next().await {
            Ok(step_result) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_succeeded",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    step_result.auth_state_changed(),
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_succeeded",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Ok(UnauthorizedRecoveryExecution { mode, phase })
            }
            Err(RefreshTokenError::Policy(error)) => Err(CodexErr::Fatal(error.to_string())),
            Err(RefreshTokenError::Permanent(failed)) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_failed_permanent",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    /*auth_state_changed*/ None,
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_failed_permanent",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Err(CodexErr::RefreshTokenFailed(failed))
            }
            Err(RefreshTokenError::Transient(other)) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_failed_transient",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    /*auth_state_changed*/ None,
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_failed_transient",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Err(CodexErr::Io(other))
            }
        };
    }

    let (mode, phase, recovery_reason) = match auth_recovery.as_ref() {
        Some(recovery) => (
            recovery.mode_name(),
            recovery.step_name(),
            Some(recovery.unavailable_reason()),
        ),
        None => ("none", "none", Some("auth_manager_missing")),
    };
    session_telemetry.record_auth_recovery(
        mode,
        phase,
        "recovery_not_run",
        debug.request_id.as_deref(),
        debug.cf_ray.as_deref(),
        debug.auth_error.as_deref(),
        debug.auth_error_code.as_deref(),
        recovery_reason,
        /*auth_state_changed*/ None,
    );
    emit_feedback_auth_recovery_tags(
        mode,
        phase,
        "recovery_not_run",
        debug.request_id.as_deref(),
        debug.cf_ray.as_deref(),
        debug.auth_error.as_deref(),
        debug.auth_error_code.as_deref(),
    );

    Err(provider.map_api_error(ApiError::Transport(transport)))
}

fn api_error_http_status(error: &ApiError) -> Option<u16> {
    match error {
        ApiError::Transport(TransportError::Http { status, .. }) => Some(status.as_u16()),
        _ => None,
    }
}

struct ApiTelemetry {
    session_telemetry: SessionTelemetry,
    auth_context: AuthRequestTelemetryContext,
    request_route_telemetry: RequestRouteTelemetry,
    auth_env_telemetry: AuthEnvTelemetry,
}

impl ApiTelemetry {
    fn new(
        session_telemetry: SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Self {
        Self {
            session_telemetry,
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
        }
    }
}

impl RequestTelemetry for ApiTelemetry {
    fn on_request(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    ) {
        let error_message = error.map(telemetry_transport_error_message);
        let status = status.map(|s| s.as_u16());
        let debug = error
            .map(extract_response_debug_context)
            .unwrap_or_default();
        self.session_telemetry.record_api_request(
            attempt,
            status,
            error_message.as_deref(),
            duration,
            self.auth_context.auth_header_attached,
            self.auth_context.auth_header_name,
            self.auth_context.retry_after_unauthorized,
            self.auth_context.recovery_mode,
            self.auth_context.recovery_phase,
            self.request_route_telemetry.endpoint,
            debug.request_id.as_deref(),
            debug.cf_ray.as_deref(),
            debug.auth_error.as_deref(),
            debug.auth_error_code.as_deref(),
            self.auth_context.agent_identity_telemetry(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: self.request_route_telemetry.endpoint,
                auth_header_attached: self.auth_context.auth_header_attached,
                auth_header_name: self.auth_context.auth_header_name,
                auth_mode: self.auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(self.auth_context.retry_after_unauthorized),
                auth_recovery_mode: self.auth_context.recovery_mode,
                auth_recovery_phase: self.auth_context.recovery_phase,
                auth_connection_reused: None,
                auth_request_id: debug.request_id.as_deref(),
                auth_cf_ray: debug.cf_ray.as_deref(),
                auth_error: debug.auth_error.as_deref(),
                auth_error_code: debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(error.is_none()),
                auth_recovery_followup_status: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.auth_env_telemetry,
        );
    }
}

impl SseTelemetry for ApiTelemetry {
    fn on_sse_poll(
        &self,
        result: &std::result::Result<
            Option<std::result::Result<Event, EventStreamError<TransportError>>>,
            tokio::time::error::Elapsed,
        >,
        duration: Duration,
    ) {
        self.session_telemetry.log_sse_event(result, duration);
    }
}

impl WebsocketTelemetry for ApiTelemetry {
    fn on_ws_request(&self, duration: Duration, error: Option<&ApiError>, connection_reused: bool) {
        let error_message = error.map(telemetry_api_error_message);
        let status = error.and_then(api_error_http_status);
        let debug = error
            .map(extract_response_debug_context_from_api_error)
            .unwrap_or_default();
        self.session_telemetry.record_websocket_request(
            duration,
            error_message.as_deref(),
            connection_reused,
            self.auth_context.agent_identity_telemetry(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: self.request_route_telemetry.endpoint,
                auth_header_attached: self.auth_context.auth_header_attached,
                auth_header_name: self.auth_context.auth_header_name,
                auth_mode: self.auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(self.auth_context.retry_after_unauthorized),
                auth_recovery_mode: self.auth_context.recovery_mode,
                auth_recovery_phase: self.auth_context.recovery_phase,
                auth_connection_reused: Some(connection_reused),
                auth_request_id: debug.request_id.as_deref(),
                auth_cf_ray: debug.cf_ray.as_deref(),
                auth_error: debug.auth_error.as_deref(),
                auth_error_code: debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(error.is_none()),
                auth_recovery_followup_status: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.auth_env_telemetry,
        );
    }

    fn on_ws_receive_failure(&self, duration: Duration) {
        self.session_telemetry
            .record_websocket_receive_failure(duration);
    }

    fn on_ws_text_event(&self, text: &str, kind: Option<&str>, duration: Duration) {
        self.session_telemetry
            .record_websocket_text_event(text, kind, duration);
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
