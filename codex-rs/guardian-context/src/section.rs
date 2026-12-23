//! Section identities survive consumer-specific transcript selection and rendering.

use crate::ConversationTranscriptEntry;
use crate::PlannedAction;
use crate::PreviousReviews;
use crate::RenderedNodeReplEvidence;
use crate::RetainedInstructionItem;
use crate::TranscriptImages;
use crate::TrustedSkills;
use crate::TrustedTool;

/// Ordered evidence with a stable section identity and source-specific content.
///
/// Variants preserve provenance: transcript entries carry their original roles,
/// root messages remain line-role-labeled, and answers are host-verified fragments.
/// Conversation, authorization and action evidence retain user-role delivery.
/// Host-attested reviews and tool identities use separate developer messages.
/// Review actions/rationales and remote tool descriptions remain untrusted.
#[derive(Clone, Debug, PartialEq)]
pub enum ContextSection<T = ConversationTranscriptEntry> {
    ConversationTranscript {
        items: Vec<T>,
    },
    RootConversation {
        content: crate::RootConversationContent,
    },
    TrustedUserAnswers {
        items: Vec<crate::TrustedUserAnswer>,
    },
    RetainedUserInstructions {
        items: Vec<RetainedInstructionItem>,
    },
    SenderUserMessages {
        text: String,
        source: Option<codex_history::RetainedSource>,
    },
    /// Starts a separate user message for the exact pending request and its permissions.
    PendingActionIntro,
    PlannedAction(PlannedAction),
    PreviousReviews(PreviousReviews),
    TrustedTool(TrustedTool),
    TrustedSkills(TrustedSkills),
    TranscriptImages(TranscriptImages),
    NodeReplEvidence(RenderedNodeReplEvidence),
    PermissionContext {
        items: Vec<String>,
    },
}
