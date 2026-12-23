//! Turn-input request and result types shared by Core's submission APIs.

use crate::AgentPath;
use crate::items::FunctionCallOutputKind;
use crate::models::ResponseItem;
use crate::protocol::AdditionalContextEntry;
use crate::protocol::InterAgentCommunication;
use crate::protocol::NonSteerableTurnKind;
use crate::protocol::ThreadSettingsOverrides;
use crate::protocol::W3cTraceContext;
use crate::user_input::UserInput;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Debug;
use std::pin::Pin;
use std::sync::Arc;
use ts_rs::TS;

/// Result of stopping an unfinished root turn so another worker can recover it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuspendTurnOutcome {
    Suspended { turn_id: String },
    NotActive,
    UnsupportedTask,
}

/// Input consumed by a regular turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TurnInput<I = UserInput> {
    UserInput {
        content: Vec<I>,
        client_id: Option<String>,
    },
    ResponseItem(ResponseItem),
    AnnotatedResponseItem(AnnotatedResponseItem),
    InterAgentCommunication(InterAgentCommunication),
}

/// A Responses API item with caller-supplied, harness-only annotations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnnotatedResponseItem {
    pub item: ResponseItem,
    #[serde(default)]
    pub annotations: ResponseItemAnnotations,
}

/// Public annotations accepted by Core; internal history metadata stays private.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseItemAnnotations {
    /// Request compaction retention for a function-call output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retain: bool,
    /// Sender-provided classification for display in history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<FunctionCallOutputKind>,
}

/// A Responses item for history injection. Wrapped items must specify a policy.
#[derive(Clone, Debug)]
pub struct InjectedResponseItem {
    pub item: ResponseItem,
    pub retention: ItemRetention,
}

impl<'de> Deserialize<'de> for InjectedResponseItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WrappedItem {
            item: ResponseItem,
            retention: ItemRetention,
        }

        let value = Value::deserialize(deserializer)?;
        if value.get("type").is_some() {
            return ResponseItem::deserialize(value)
                .map(Self::from)
                .map_err(serde::de::Error::custom);
        }

        let WrappedItem { item, retention } =
            WrappedItem::deserialize(value).map_err(serde::de::Error::custom)?;
        Ok(Self { item, retention })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ItemRetention {
    /// Raw items use the thread's configured retention rules.
    #[serde(skip)]
    Unspecified,
    /// Apply ordinary history rules even when the thread retains client developer messages.
    Default,
    /// Carry the item into later context windows and newly spawned children.
    Always,
    /// Carry the item into later windows of this thread and exclude it from spawned agents.
    AlwaysInThread,
    /// Carry the item into spawned agents while it is in the parent's context.
    /// Each thread applies ordinary retention when its own context window changes.
    AlwaysInChildren,
}

impl From<ResponseItem> for InjectedResponseItem {
    fn from(item: ResponseItem) -> Self {
        Self {
            item,
            retention: ItemRetention::Unspecified,
        }
    }
}

/// One turn input and the context that follows it through submission.
///
/// Callers choose start-or-steer, idle-start, or steer-only behavior through
/// the corresponding `CodexThread` method.
#[derive(Clone, Debug)]
pub struct TurnInputRequest<I = UserInput> {
    pub input: TurnInput<I>,
    /// Host-supplied, extension-keyed data for this user input's completion.
    /// Travels with the individual input and is never included in model input.
    pub user_input_extension_data: BTreeMap<String, Value>,
    pub thread_settings: ThreadSettingsOverrides,
    pub start: TurnStartOptions,
    /// Replaces submitted client context when present; omission preserves it and an empty map clears it.
    pub additional_context: Option<BTreeMap<String, AdditionalContextEntry>>,
    pub responsesapi_client_metadata: ResponsesApiClientMetadataUpdate,
    pub trace: Option<W3cTraceContext>,
}

/// An optional replacement followed by a patch to the turn's client metadata.
#[derive(Clone, Debug, Default)]
pub struct ResponsesApiClientMetadataUpdate {
    /// Replaces the existing map, including when empty.
    pub replacement: Option<HashMap<String, String>>,
    /// Adds or overwrites keys without removing other entries.
    pub patch: Option<HashMap<String, String>>,
}

/// Attribution retained across recovery, sleep, and model-context compaction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct TurnAttribution {
    pub turn_id: String,
    /// Opaque client ID for this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_turn_id: Option<String>,
    pub turn_trigger: Option<String>,
    pub parent_turn_id: Option<String>,
    pub initiating_agent_path: Option<AgentPath>,
    pub root_turn_id: Option<String>,
}

impl TurnAttribution {
    /// Carries turn lineage into start options. Recovery restores the caller's ID separately.
    pub fn start_options(&self) -> TurnStartOptions {
        TurnStartOptions {
            turn_trigger: self.turn_trigger.clone(),
            parent_turn_id: self.parent_turn_id.clone(),
            initiating_agent_path: self.initiating_agent_path.clone(),
            root_turn_id: self.root_turn_id.clone(),
            ..Default::default()
        }
    }
}

/// Request to resume sampling for an interrupted regular turn.
///
/// Sampling restarts under `turn_id`, which must be the ID already recorded
/// for that turn.
#[derive(Clone, Debug)]
pub struct RecoverTurnRequest {
    pub turn_id: String,
    pub thread_settings: ThreadSettingsOverrides,
    pub trace: Option<W3cTraceContext>,
    /// Cache lifetime to reapply when resuming this turn.
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    /// Program recorded in the interrupted turn's persisted context.
    pub cyber_access_program: Option<CyberAccessProgram>,
}

impl<I> TurnInputRequest<I> {
    /// Creates turn input that can be passed to one of the submission methods.
    pub fn new(input: TurnInput<I>) -> Self {
        Self {
            input,
            user_input_extension_data: BTreeMap::new(),
            thread_settings: ThreadSettingsOverrides::default(),
            start: TurnStartOptions::default(),
            additional_context: None,
            responsesapi_client_metadata: ResponsesApiClientMetadataUpdate::default(),
            trace: None,
        }
    }

    /// Creates ordinary user input without a client-provided message id.
    pub fn user_input(content: Vec<I>) -> Self {
        Self::new(TurnInput::UserInput {
            content,
            client_id: None,
        })
    }

    /// Persistent thread settings applied when Core accepts this input.
    ///
    /// Settings are applied for both `Started` and `Steered`. A steered input
    /// cannot change its already-active turn context, so those settings apply
    /// to subsequent turns. `NotSubmitted` leaves them unapplied.
    pub fn with_thread_settings(mut self, thread_settings: ThreadSettingsOverrides) -> Self {
        self.thread_settings = thread_settings;
        self
    }

    /// Options for new turns, also consulted for input provenance and active-turn
    /// compatibility when steering.
    pub fn on_start(mut self, start: TurnStartOptions) -> Self {
        self.start = start;
        self
    }

    /// Context submitted with the input whether this request starts or steers.
    pub fn with_additional_context(
        mut self,
        additional_context: impl Into<Option<BTreeMap<String, AdditionalContextEntry>>>,
    ) -> Self {
        self.additional_context = additional_context.into();
        self
    }

    /// Replaces Responses client metadata whether this request starts or steers.
    pub fn with_responses_metadata(
        mut self,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Self {
        self.responsesapi_client_metadata.replacement = responsesapi_client_metadata;
        self
    }

    /// Adds or overwrites Responses client metadata entries after any replacement.
    pub fn with_responses_metadata_patch(
        mut self,
        responsesapi_client_metadata_patch: Option<HashMap<String, String>>,
    ) -> Self {
        self.responsesapi_client_metadata.patch = responsesapi_client_metadata_patch;
        self
    }

    /// Trace context used when this request crosses the session loop.
    pub fn with_trace(mut self, trace: Option<W3cTraceContext>) -> Self {
        self.trace = trace;
        self
    }
}

/// How Core should route submitted turn input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TurnInputMode {
    /// Start a regular turn when idle, otherwise steer the active regular turn.
    StartOrSteer,
    /// Start only when the thread is idle.
    StartIfIdle,
    /// Start an internal continuation when idle.
    /// Reject if another task has started since the expected previous turn.
    ContinueIfIdle { expected_previous_turn_id: String },
    /// Steer only if this exact turn is active.
    Steer { expected_turn_id: String },
}

/// Requested cyber treatment for an OpenAI model turn.
/// Authorization and model-tier restrictions remain server-owned.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum CyberAccessProgram {
    Standard,
    DaybreakBlue,
    DaybreakRed,
}

/// One fresh turn's intent. Neither the target nor access is client-selected.
#[derive(Clone, Debug)]
pub struct CyberFallbackRequest {
    pub mode: CyberFallbackMode,
    pub progress: Arc<dyn CyberFallbackProgressSink>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CyberFallbackMode {
    Offer,
    Auto,
}

/// Bound to the submitting listener. Resolve only after delivery is ordered
/// before the terminal event. A lost listener returns false to prevent dispatch.
pub trait CyberFallbackProgressSink: Debug + Send + Sync {
    fn send(
        &self,
        progress: CyberFallbackProgress,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CyberFallbackProgress {
    pub turn_id: String,
    pub recovery_id: String,
    pub from_model: String,
    pub to_model: String,
    pub to_program: CyberAccessProgram,
    pub phase: CyberFallbackPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CyberFallbackPhase {
    Offer,
    Started,
    Finished { outcome: CyberFallbackOutcome },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CyberFallbackOutcome {
    Answered,
    Refused,
    Failed,
    Cancelled,
}

/// Minimum lifetime requested for new prompt cache entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PromptCacheTtl {
    #[serde(rename = "30m")]
    ThirtyMinutes,
    #[serde(rename = "12h")]
    TwelveHours,
}

/// Options for the new-turn branch of a submission.
///
/// Core only records these options when input starts a turn. When input steers,
/// `final_output_json_schema` is a compatibility requirement: Core only
/// accepts the steer if the active turn already uses the same schema. For
/// child input, Core also compares root lineage to detect ambiguity.
#[derive(Clone, Debug, Default)]
pub struct TurnStartOptions {
    /// Opaque client ID for a new turn or recovery of that same turn.
    pub client_turn_id: Option<String>,
    /// Fallback workspace kind for the new turn's model requests and analytics.
    pub inferred_workspace_kind: Option<String>,
    /// Source classification for this request. Recorded on new turns and captured
    /// as input provenance when steering, without changing the active turn's trigger.
    pub turn_trigger: Option<String>,
    /// Structured-output schema for a new turn. When steering, Core rejects
    /// the input if the active turn uses a different schema.
    pub final_output_json_schema: Option<Value>,
    /// Direct-only tool namespaces for a new turn. Omission inherits the thread's
    /// configuration. An empty list clears it for this turn. Ignored when steering.
    pub direct_only_tool_namespaces: Option<Vec<String>>,
    /// Service tier for a new turn, without changing the thread's preference.
    pub service_tier: Option<String>,
    /// Lifetime requested for new Responses prompt cache entries during this turn.
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    /// Parent turn lineage recorded if this request starts a new turn.
    pub parent_turn_id: Option<String>,
    /// Agent owning the parent turn, retained when recovering delegated work.
    pub initiating_agent_path: Option<AgentPath>,
    /// Causal root turn lineage recorded if this request starts a new turn.
    pub root_turn_id: Option<String>,
    /// Explicit cyber treatment for this turn. Omission preserves the backend's
    /// automatic behavior.
    pub cyber_access_program: Option<CyberAccessProgram>,
    /// A live listener and its opt-in for this submission only. Never restored or inherited.
    pub cyber_fallback: Option<CyberFallbackRequest>,
    /// Client attribution copied when spawning a child. Applied only to its initial
    /// turn; later parent updates do not change this snapshot.
    pub inherited_client_metadata: HashMap<String, String>,
}

/// What Core did with input submitted through `start_or_steer_turn`.
///
/// Started and Steered only mean Core accepted the input for turn processing. They
/// do not wait for user-prompt hooks, updating the in-memory model context,
/// rollout persistence, or sampling. The returned root is the accepted turn's
/// resolved causal root, including when steering preserves an existing turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TurnInputSubmission {
    /// Core accepted an agent follow-up through native message delivery. The
    /// receiving turn may still be running or finishing, so no turn ID is implied.
    Accepted,
    /// Core started a turn. Persistent thread settings and start options were applied.
    Started {
        turn_id: String,
        root_turn_id: String,
        /// User message item ID for a nonempty [`TurnInput::UserInput`], if submitted.
        user_item_uuid: Option<uuid::Uuid>,
    },
    /// Core steered an active turn. Persistent thread settings were applied for
    /// subsequent turns. No new turn was created, so lineage metadata was not
    /// recorded. If the request included `final_output_json_schema`, the active
    /// turn already used the same schema.
    Steered {
        turn_id: String,
        root_turn_id: String,
        /// User message item ID for a nonempty [`TurnInput::UserInput`], if submitted.
        user_item_uuid: Option<uuid::Uuid>,
    },
    /// Core rejected the input without applying settings or start options.
    NotSubmitted { reason: NotSubmittedReason },
}

/// What Core did with input submitted only for an idle turn start.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartIfIdleSubmission {
    /// Core started a turn. Persistent thread settings and start options were applied.
    Started {
        turn_id: String,
        root_turn_id: String,
        /// User message item ID for a nonempty [`TurnInput::UserInput`], if submitted.
        user_item_uuid: Option<uuid::Uuid>,
    },
    /// Core rejected the input without applying settings or start options.
    NotSubmitted { reason: NotSubmittedReason },
}

/// What Core did with input submitted only for steering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SteerSubmission {
    /// Core steered an active turn. Persistent thread settings were applied for
    /// subsequent turns.
    Steered {
        turn_id: String,
        /// User message item ID for a nonempty [`TurnInput::UserInput`], if submitted.
        user_item_uuid: Option<uuid::Uuid>,
    },
    /// Core rejected the input without applying settings.
    NotSubmitted { reason: NotSubmittedReason },
}

/// Why Core did not accept submitted turn input for turn processing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotSubmittedReason {
    /// New work superseded the expected previous turn of an internal continuation.
    Superseded,

    /// The host is draining and no longer permits new regular turns.
    ServerDraining,

    /// `start_turn_if_idle` found an active turn.
    NotIdle,

    /// `start_turn_if_idle` yielded to higher-priority trigger-turn mailbox input.
    PendingTriggerTurn,

    /// `start_turn_if_idle` received automatic non-user input for a turn that
    /// would run in Plan mode.
    PlanMode,

    /// `steer_turn` found no active turn.
    NoActiveTurn,

    /// `steer_turn` found a different active turn.
    ExpectedTurnMismatch { expected: String, actual: String },

    /// `start_or_steer_turn` or `steer_turn` found an active turn that does not accept steering.
    ActiveTurnNotSteerable { turn_kind: NonSteerableTurnKind },

    /// `start_or_steer_turn` or `steer_turn` required a final output schema
    /// that differs from the active turn's schema.
    ActiveTurnOutputSchemaMismatch,

    /// `start_or_steer_turn` or `steer_turn` reached a steering path with empty user input.
    EmptyInput,
}
