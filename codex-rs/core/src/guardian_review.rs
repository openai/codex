//! Host adapters and assessment results for Guardian review.
//! The extension supplies agent startup and owns the reviewer pool and its lifecycle.

pub use crate::guardian::GuardianReviewSession;
pub use crate::guardian::GuardianReviewState;
pub use crate::guardian::PreparedGuardianContext;
pub use crate::guardian::ShadowTranscript;
pub use crate::guardian::prepare_review_prewarm;
pub use crate::mcp_tool_call::conversation_history::conversation_history_tools;

use crate::session::session::Session;
use codex_history::RolloutItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianResponseAttribution;
use codex_protocol::protocol::RawResponseCompletedEvent;
use codex_protocol::protocol::TokenUsage;
use std::sync::Arc;
use std::sync::Weak;

/// Reviewers are pooled across turns, so only the requesting thread is bound here.
pub(crate) struct GuardianParent(pub(crate) Weak<Session>);

/// Match Code Mode exec outputs against the actor's complete, retained tool inventory.
pub fn exec_output_matcher(
    thread: &crate::CodexThread,
) -> impl Fn(&ResponseItem, &[String]) -> bool + '_ {
    let calls = &thread.session.services.executed_tool_calls;
    move |output, names| calls.exec_output_matches(output, names)
}

impl crate::CodexThread {
    /// Save a classifier response on the requesting turn, even after that turn ends.
    pub async fn record_guardian_usage(
        &self,
        attribution: GuardianResponseAttribution,
        response_id: String,
        usage: TokenUsage,
    ) {
        let item = guardian_usage_item(attribution, response_id, usage);
        self.session.persist_rollout_items(&[item]).await;
    }
}

pub(crate) fn guardian_usage_item(
    attribution: GuardianResponseAttribution,
    response_id: String,
    usage: TokenUsage,
) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::RawResponseCompleted(RawResponseCompletedEvent {
        response_id,
        guardian: Some(attribution),
        token_usage: Some(usage),
        usage_metadata: None,
    }))
}

/// Opts a root into session-owned evidence saves that survive turn cancellation.
/// Install at thread startup. Reviewers do not wait for these writes.
pub struct PreserveReviewWrites;

/// Retrieval guidance for the tools installed in a private verdict session.
#[derive(Clone)]
pub enum ReviewRetrieval {
    ConversationHistory,
    Extension(std::sync::Arc<str>),
    PersistentShadow(std::sync::Arc<str>),
}

/// How the host requests review of a single recorded tool call.
pub enum RecordedReviewMode {
    Transcript {
        root_evidence: Option<codex_app_server_protocol::GuardianRootEvidence>,
    },
    /// Route pending history under the recorded review deadline.
    Attached(codex_extension_api::ExtensionFuture<'static, Result<(), ReviewPreparationError>>),
}

impl RecordedReviewMode {
    pub(crate) fn root_evidence(&self) -> Option<&codex_app_server_protocol::GuardianRootEvidence> {
        match self {
            Self::Transcript { root_evidence } => root_evidence.as_ref(),
            Self::Attached(_) => None,
        }
    }
}

/// The result of checking a recorded call without executing it.
#[derive(Debug, PartialEq, Eq)]
pub struct GuardianReviewResult {
    pub call_id: String,
    pub assessment: codex_guardian_reviewer::GuardianAssessment,
}

/// Scope backend reviewer attribution to the provider-selected Guardian model.
pub fn reviewer_headers(config: &crate::config::Config) -> crate::CodexResponsesHeaders {
    let provider = codex_model_provider::create_model_provider(
        config.model_provider.clone(),
        /*auth_manager*/ None,
    );
    crate::CodexResponsesHeaders {
        model: provider.approval_review_preferred_model().to_owned(),
        headers: http::HeaderMap::from_iter([(
            http::HeaderName::from_static("x-codex-guardian"),
            http::HeaderValue::from_static("reviewer"),
        )]),
    }
}

/// The shadow strategy selected once for an enrolled root and its workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowVariant {
    DedicatedTurn,
    Persistent,
}

impl ShadowVariant {
    pub fn label(self) -> &'static str {
        match self {
            Self::DedicatedTurn => "dedicated_turn",
            Self::Persistent => "persistent",
        }
    }
}

/// Kept out of the authoritative reviewer slot so routing and prewarming stay unchanged.
pub struct ShadowReviewer {
    /// A restarted shadow excludes activity from when Auto Review was off.
    pub replay_actor_history: bool,
    pub variant: ShadowVariant,
    pub reviewer: std::sync::Arc<dyn AttachedReviewer>,
    /// Cancels in-flight shadows on intake failure, shutdown or leaving Auto Review.
    pub cancellation: tokio_util::sync::CancellationToken,
}

/// Marks the private inference thread, which must never forward items to its parent.
pub struct ShadowReviewSession;

/// Safe to report with a review ID before a verdict has started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReviewPreparationError {
    #[error("Guardian board evidence is unavailable")]
    EvidenceUnavailable,
    #[error("timed out preparing Guardian review")]
    PreparationTimedOut,
    #[error("reviewer is unavailable")]
    ReviewerUnavailable,
    #[error("evidence delivery failed")]
    DeliveryFailed,
    #[error("preparation was cancelled")]
    Cancelled,
}

/// A thread's synchronous reviewer. Reserve the conversation and admit the
/// available evidence for each attempt, including retries.
pub trait AttachedReviewer: Send + Sync {
    fn retrieval(&self) -> ReviewRetrieval;

    /// Number of distinct subscribed originals received by this reviewer.
    fn subscribed_post_count(&self) -> u64;

    /// Resolve the worker's currently loaded root. The root actor uses its own reset signal.
    fn root_thread(
        &self,
    ) -> codex_extension_api::ExtensionFuture<'_, Option<std::sync::Arc<crate::CodexThread>>>;

    fn prepare<'a>(
        &'a self,
        setup: &'a PreparedGuardianContext,
        cancel: &'a tokio_util::sync::CancellationToken,
    ) -> codex_extension_api::ExtensionFuture<
        'a,
        Result<Box<dyn PreparedAssessment>, ReviewPreparationError>,
    >;
}

/// Additional evidence for a single review. Only an ordered prefix may be included.
#[derive(Clone, Default)]
pub struct OptionalReviewInputs {
    pub items: Vec<ResponseItem>,
    /// The caller has more evidence than it supplied.
    pub has_more: bool,
}

/// Estimate one input using the same accounting as the complete review request.
pub fn review_input_tokens(item: &ResponseItem) -> usize {
    usize::try_from(crate::context_manager::estimate_item_token_count(item)).unwrap_or(usize::MAX)
}

/// Holds the model session until the host accepts or discards its verdict.
/// Dropping an interrupted reservation discards its partially admitted conversation.
pub trait PreparedAssessment: Send + Sync {
    /// Only persistent shadows take mail. Dedicated verdict turns remain the default.
    fn shadow_mail(&self) -> Option<&dyn ShadowMail> {
        None
    }
    fn runtime(&self) -> &GuardianReviewSession;
    /// How the reviewer was acquired for this request.
    fn session_kind(&self) -> codex_analytics::GuardianReviewSessionKind;
    /// A fork can start either cold or with a prior completed review.
    fn has_prior_review_context(&self) -> bool;
    fn take_optional_inputs(&mut self) -> OptionalReviewInputs;
    /// The count excludes the required action and any omission notice.
    fn finish(
        self: Box<Self>,
        disposition: codex_guardian_reviewer::SessionDisposition,
        included: usize,
    );
}

/// Resolves one assessment in a shared conversation. Dropping the future cancels only this request.
pub trait ShadowMail: Send + Sync {
    fn review<'a>(
        &'a self,
        review_id: &'a str,
        start: codex_protocol::turn_input::TurnStartOptions,
        deny_threshold_basis_points: Option<u16>,
        action: Vec<codex_protocol::models::ResponseItem>,
        transcript: Option<Arc<ShadowTranscript>>,
    ) -> codex_extension_api::ExtensionFuture<
        'a,
        codex_guardian_reviewer::GuardianReviewSessionOutcome,
    >;
}

/// Supplies evidence for an already scheduled persistent Guardian call.
pub trait ShadowEvidenceSource: Send + Sync {
    /// Select the acting agent's capture for the admitted requests, in mailbox order.
    fn transcript(
        &self,
        mail: &[&codex_protocol::protocol::InterAgentCommunication],
    ) -> Option<Arc<ShadowTranscript>>;

    /// Check for pending posts without reading their text or budgeting a request.
    fn has_unread(&self, recorded: usize) -> bool;

    /// Return whole subscribed posts within the available token budget, starting
    /// after the recorded prefix. Reads are repeatable. New posts never schedule a call.
    fn unread(
        &self,
        recorded: usize,
        available: usize,
    ) -> codex_extension_api::ExtensionFuture<'_, anyhow::Result<OptionalReviewInputs>>;
}

// Leave space for the envelope when Core retains unsampled mail during compaction.
pub const SHADOW_MAIL_TOKENS: usize =
    crate::compact_pending_input::MAX_RETAINED_AGENT_MESSAGE_TOKENS as usize - 128;
