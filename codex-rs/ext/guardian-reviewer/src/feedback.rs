//! Selects failed reviews for opt-in feedback and bounds each serialized record.
//! The host supplies captured context; records outlive short-lived reviewer sessions.

use crate::GuardianReviewResponse;
use crate::GuardianReviewSessionOutcome;
use codex_feedback::GuardianReviewRecord;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::GuardianAssessmentOutcome;
use serde::Serialize;
use std::io;
use std::io::Write;

const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize)]
struct ReviewFeedbackRecord<'a> {
    review_id: Option<&'a str>,
    reviewed_thread_id: ThreadId,
    reviewed_turn_id: &'a str,
    target_item_id: Option<&'a str>,
    reviewer_thread_id: ThreadId,
    reviewer_request_id: Option<&'a str>,
    reviewer_response_id: Option<&'a str>,
    truncated: Option<&'a codex_guardian_context::TruncatedBytes>,
    model: &'a str,
    status: &'a str,
    decision: Option<&'a str>,
    action: &'a str,
    action_truncated: bool,
    instructions: Option<&'a str>,
    history: Vec<&'a ResponseItem>,
    context_omitted: bool,
}

/// Context captured by the host only after feedback policy selects a failed review.
pub struct ReviewFeedbackContext<'a> {
    pub review_id: Option<&'a str>,
    pub reviewed_thread_id: ThreadId,
    pub reviewed_turn_id: &'a str,
    pub target_item_id: Option<&'a str>,
    pub reviewer_thread_id: ThreadId,
    pub model: &'a str,
    pub action: &'a str,
    pub action_truncated: bool,
    pub instructions: Option<&'a str>,
    pub history: Vec<&'a ResponseItem>,
}

/// Host-supplied opt-in and persistence facts for the reviewed session.
pub struct ReviewFeedbackSettings {
    pub enabled: bool,
    pub ephemeral: bool,
}

pub struct FailedReviewFeedback<'a> {
    status: &'static str,
    response: Option<&'a GuardianReviewResponse>,
}

impl<'a> FailedReviewFeedback<'a> {
    pub fn for_outcome(
        outcome: &'a GuardianReviewSessionOutcome,
        settings: ReviewFeedbackSettings,
    ) -> Option<Self> {
        if !settings.enabled || settings.ephemeral {
            return None;
        }
        let (status, response) = match outcome {
            GuardianReviewSessionOutcome::Completed(Ok(Some(response))) => {
                match response.assessment() {
                    Ok(assessment) if assessment.outcome == GuardianAssessmentOutcome::Allow => {
                        return None;
                    }
                    Ok(_) => ("denied", Some(response)),
                    Err(_) => ("invalid_decision", Some(response)),
                }
            }
            GuardianReviewSessionOutcome::Completed(Ok(None)) => ("missing_decision", None),
            GuardianReviewSessionOutcome::Completed(Err(_))
            | GuardianReviewSessionOutcome::PromptBuildFailed(_)
            | GuardianReviewSessionOutcome::InputBudgetExceeded
            | GuardianReviewSessionOutcome::SessionFailed { .. } => ("failed", None),
            GuardianReviewSessionOutcome::TimedOut => ("timed_out", None),
            GuardianReviewSessionOutcome::Aborted => ("aborted", None),
            // Updated authorization requires a new review, not failed-decision feedback.
            GuardianReviewSessionOutcome::StaleAuthorization => return None,
        };
        Some(Self { status, response })
    }

    pub fn into_record(self, context: ReviewFeedbackContext<'_>) -> Option<GuardianReviewRecord> {
        let inference = self
            .response
            .and_then(|response| response.inference.as_ref());
        ReviewFeedbackRecord {
            review_id: context.review_id,
            reviewed_thread_id: context.reviewed_thread_id,
            reviewed_turn_id: context.reviewed_turn_id,
            target_item_id: context.target_item_id,
            reviewer_thread_id: context.reviewer_thread_id,
            reviewer_request_id: inference.and_then(|ids| ids.request_id.as_deref()),
            reviewer_response_id: inference.map(|ids| ids.response_id.as_str()),
            truncated: self
                .response
                .and_then(|response| response.truncated.as_ref()),
            model: context.model,
            action: context.action,
            action_truncated: context.action_truncated,
            instructions: context.instructions,
            history: context.history,
            status: self.status,
            decision: self.response.map(GuardianReviewResponse::raw),
            context_omitted: false,
        }
        .into_record()
    }
}

impl ReviewFeedbackRecord<'_> {
    fn into_record(mut self) -> Option<GuardianReviewRecord> {
        let mut buffer = BoundedBuffer(Vec::new());
        if serde_json::to_writer(&mut buffer, &self).is_err() {
            // Preserve the action and decision even when optional reviewer history is too large.
            self.instructions = None;
            self.history.clear();
            self.context_omitted = true;
            buffer = BoundedBuffer(Vec::new());
            if serde_json::to_writer(&mut buffer, &self).is_err() {
                tracing::warn!("Guardian feedback action and decision exceed the record limit");
                return None;
            }
        }
        Some(GuardianReviewRecord::new(self.reviewed_thread_id, buffer.0))
    }
}

struct BoundedBuffer(Vec<u8>);

impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RECORD_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::other(
                "Guardian feedback record exceeds its size limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "feedback_tests.rs"]
mod tests;
