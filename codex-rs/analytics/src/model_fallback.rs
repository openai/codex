//! Each model fallback phase is independent of the logical turn's one terminal event.
//! Keep the original block observable even when a retry later answers.

use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexRuntimeMetadata;
use codex_protocol::turn_input::CyberAccessProgram;
use serde::Serialize;

pub(crate) const EVENT_TYPE: &str = "codex_model_fallback";

/// One decision on a structured cyber block, or a phase of its single retry.
/// Use the same opaque recovery ID and catalog model slugs for the entire recovery.
#[derive(Clone, Serialize)]
pub struct CodexModelFallbackEvent {
    pub thread_id: String,
    pub turn_id: String,
    pub recovery_id: String,
    pub policy_version: &'static str,
    pub source_model: String,
    pub target_model: Option<String>,
    pub mode: ModelFallbackMode,
    /// Both programs describe the target. Leave the resolved value unknown
    /// unless the service confirmed it independently of the request.
    pub requested_program: Option<CyberAccessProgram>,
    pub resolved_program: Option<CyberAccessProgram>,
    #[serde(flatten)]
    pub phase: ModelFallbackPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFallbackMode {
    Offer,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ModelFallbackPhase {
    /// No skip reason means eligible. Visibility is measured by the client.
    Evaluated {
        skip_reason: Option<ModelFallbackSkipReason>,
    },
    RetryStarted,
    /// Duration spans dispatch through the final outcome, including tool steps.
    RetryFinished {
        outcome: ModelFallbackOutcome,
        duration_ms: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFallbackSkipReason {
    GateDisabled,
    UnsupportedHost,
    UnsupportedTurn,
    AccessUnknown,
    DaybreakOff,
    SourceIneligible,
    NoEligibleTarget,
    ModelLocked,
    IncompatibleSettings,
    ContextLimit,
    BudgetExhausted,
    AttemptUnsafe,
    ListenerUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFallbackOutcome {
    Answered,
    CyberRefusal,
    OtherRefusal,
    AccessDenied,
    UsageLimit,
    Cancelled,
    Failed,
    NoAnswer,
}

#[derive(Serialize)]
pub(crate) struct ModelFallbackEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: ModelFallbackEventParams,
}

#[derive(Serialize)]
pub(crate) struct ModelFallbackEventParams {
    pub(crate) schema_version: u8,
    pub(crate) occurred_at_ms: u64,
    pub(crate) session_id: String,
    pub(crate) app_server_client: CodexAppServerClientMetadata,
    pub(crate) runtime: CodexRuntimeMetadata,
    #[serde(flatten)]
    pub(crate) event: CodexModelFallbackEvent,
}
