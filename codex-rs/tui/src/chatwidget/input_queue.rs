//! Queued user input and pending-steer state for `ChatWidget`.
//!
//! This module keeps the mutable input queues together so `ChatWidget` can
//! apply UI/protocol effects around a focused reducer-style state bag.

use std::collections::VecDeque;

use super::MessageDelivery;
use super::PendingSteer;
use super::QueuedUserMessage;
use super::UserMessage;
use super::UserMessageHistoryRecord;
use super::UserMessageSource;
use super::user_message_preview_text;
use crate::bottom_pane::QueuedInputAction;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PendingInputPreview {
    pub(super) queued_messages: Vec<String>,
    pub(super) pending_steers: Vec<String>,
    pub(super) rejected_steers: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct InputQueueState {
    /// Client IDs still in the widget's app mailbox, in submission order.
    pub(super) awaiting_dispatch: Vec<(String, super::user_messages::DispatchReceipt)>,
    /// The visible draft confirmed during startup, awaiting the protected-input handoff.
    pub(super) startup_submission: Option<super::startup_submission::StartupSubmission>,
    /// User inputs queued while a turn is in progress.
    pub(super) queued_user_messages: VecDeque<QueuedUserMessage>,
    /// History records for queued user messages. Slash commands such as `/goal`
    /// can render history that differs from the text submitted to core, so this
    /// stays in lockstep with `queued_user_messages`, with missing entries
    /// treated as user-message text.
    pub(super) queued_user_message_history_records: VecDeque<UserMessageHistoryRecord>,
    /// A user turn has been submitted to core, but `TurnStarted` has not arrived yet.
    pub(super) user_turn_pending_start: bool,
    pub(super) pending_user_message_client_id: Option<String>,
    pub(super) pending_user_message_history_record: Option<UserMessageHistoryRecord>,
    /// User messages that tried to steer a non-regular turn and must be retried first.
    pub(super) rejected_steers_queue: VecDeque<UserMessage>,
    /// The origin of each rejected steer, kept in lockstep with its message.
    pub(super) rejected_steer_sources: VecDeque<UserMessageSource>,
    /// History records for rejected steers. Slash commands such as `/goal` can
    /// render history that differs from the text submitted to core, so this stays
    /// in lockstep with `rejected_steers_queue`, with missing entries treated as
    /// user-message text.
    pub(super) rejected_steer_history_records: VecDeque<UserMessageHistoryRecord>,
    /// Steers already submitted to core but not yet committed into history.
    pub(super) pending_steers: VecDeque<PendingSteer>,
    /// When set, the next interrupt should resubmit all pending steers as one
    /// fresh user turn instead of restoring them into the composer.
    pub(super) submit_pending_steers_after_interrupt: bool,
    pub(super) suppress_queue_autosend: bool,
    /// Don't let a queued command replace a picker opened during a turn.
    pub(super) wait_for_picker: bool,
    pub(super) picker_handoff: std::sync::Weak<()>,
    /// Independent of settings suppression, which a drained event can set.
    pub(super) resume_handoff: std::sync::Weak<()>,
    pub(super) transcript_copy: std::sync::Weak<crate::copy_input_guard::CopyInputGuard>,
    /// Hold submissions while a usage failure or backend-directed model fallback is resolved.
    pub(super) rate_limit_recovery_pending: bool,
    /// Pause for user recovery (for example an image or permission failure), independent of delivery.
    pub(super) recovered_queue: bool,
    pub(super) recovered_answers: bool,
}

impl InputQueueState {
    pub(super) fn take_submitted_message(
        &mut self,
        client_id: &str,
        prompt: &mut Option<UserMessage>,
        source: UserMessageSource,
    ) -> Option<(UserMessage, UserMessageHistoryRecord, UserMessageSource)> {
        if self.pending_user_message_client_id.as_deref() == Some(client_id) {
            self.pending_user_message_client_id = None;
            self.user_turn_pending_start = false;
            let history = self
                .pending_user_message_history_record
                .take()
                .unwrap_or(UserMessageHistoryRecord::UserMessageText);
            prompt.take().map(|message| (message, history, source))
        } else {
            self.take_pending_steer(client_id)
                .map(|p| (p.user_message, p.history_record, p.source))
        }
    }

    /// A snapshot may outlive this widget's mailbox. Recover messages whose
    /// commands have not reached the dispatcher as editable local input.
    /// Every tracked command is already a model turn, including those starting with `!` or `/`.
    pub(super) fn recover_undispatched(
        &mut self,
        prompt: &mut Option<UserMessage>,
        source: UserMessageSource,
    ) {
        let waiting = std::mem::take(&mut self.awaiting_dispatch);
        for (id, receipt) in waiting.into_iter().rev() {
            if let Some((message, history, source)) =
                self.take_submitted_message(&id, prompt, source)
            {
                self.queued_user_messages.push_front(QueuedUserMessage {
                    delivery: MessageDelivery::AwaitingDispatch(receipt),
                    source,
                    ..QueuedUserMessage::new(message, QueuedInputAction::Literal)
                });
                self.queued_user_message_history_records.push_front(history);
            }
        }
    }

    pub(super) fn take_pending_steer(&mut self, client_id: &str) -> Option<PendingSteer> {
        let index = self
            .pending_steers
            .iter()
            .position(|pending| pending.client_id == client_id)?;
        self.pending_steers.remove(index)
    }

    pub(super) fn submissions_paused(&self) -> bool {
        self.suppress_queue_autosend
            || self.transcript_copy.strong_count() > 0
            || self.resume_handoff.strong_count() > 0
    }

    pub(super) fn has_unconfirmed_messages(&self) -> bool {
        self.queued_user_messages
            .iter()
            .any(QueuedUserMessage::is_unconfirmed)
            || self
                .pending_steers
                .iter()
                .any(|steer| steer.needs_confirmation)
    }

    pub(super) fn has_queued_follow_up_messages(&self) -> bool {
        !self.rejected_steers_queue.is_empty() || !self.queued_user_messages.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.awaiting_dispatch.clear();
        self.startup_submission = None;
        self.recovered_queue = false;
        self.recovered_answers = false;
        self.queued_user_messages.clear();
        self.queued_user_message_history_records.clear();
        self.user_turn_pending_start = false;
        self.pending_user_message_client_id = None;
        self.pending_user_message_history_record = None;
        self.rejected_steers_queue.clear();
        self.rejected_steer_sources.clear();
        self.rejected_steer_history_records.clear();
        self.pending_steers.clear();
        self.submit_pending_steers_after_interrupt = false;
        self.rate_limit_recovery_pending = false;
    }

    pub(super) fn preview(&self) -> PendingInputPreview {
        let queued_messages = self
            .queued_user_messages
            .iter()
            .enumerate()
            .map(|(idx, message)| {
                user_message_preview_text(
                    message,
                    self.queued_user_message_history_records.get(idx),
                )
            })
            .collect();
        let pending_steers = self
            .pending_steers
            .iter()
            .map(|steer| {
                user_message_preview_text(&steer.user_message, Some(&steer.history_record))
            })
            .collect();
        let rejected_steers = self
            .rejected_steers_queue
            .iter()
            .enumerate()
            .map(|(idx, message)| {
                user_message_preview_text(message, self.rejected_steer_history_records.get(idx))
            })
            .collect();

        PendingInputPreview {
            queued_messages,
            pending_steers,
            rejected_steers,
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn preview_keeps_queue_categories_separate() {
        let mut state = InputQueueState::default();
        state
            .queued_user_messages
            .push_back(UserMessage::from("queued").into());
        state
            .rejected_steers_queue
            .push_back(UserMessage::from("rejected"));
        state.pending_steers.push_back(PendingSteer {
            client_id: "test-submission".to_string(),
            admitted_turn_id: None,
            retry_on_interrupt: false,
            needs_confirmation: false,
            optimistically_rendered: false,
            user_message: UserMessage::from("pending"),
            history_record: UserMessageHistoryRecord::UserMessageText,
            source: UserMessageSource::Prompt,
            compare_key: crate::chatwidget::user_messages::PendingSteerCompareKey {
                message: "pending".to_string(),
                image_count: 0,
            },
        });

        assert_eq!(
            state.preview(),
            PendingInputPreview {
                queued_messages: vec!["queued".to_string()],
                pending_steers: vec!["pending".to_string()],
                rejected_steers: vec!["rejected".to_string()],
            }
        );
    }

    #[test]
    fn clear_resets_all_input_queues() {
        let mut state = InputQueueState::default();
        state
            .queued_user_messages
            .push_back(UserMessage::from("queued").into());
        state
            .rejected_steers_queue
            .push_back(UserMessage::from("rejected"));
        state.user_turn_pending_start = true;
        state.submit_pending_steers_after_interrupt = true;

        state.clear();

        assert!(state.queued_user_messages.is_empty());
        assert!(state.queued_user_message_history_records.is_empty());
        assert!(!state.user_turn_pending_start);
        assert!(state.rejected_steers_queue.is_empty());
        assert!(state.rejected_steer_history_records.is_empty());
        assert!(state.pending_steers.is_empty());
        assert!(!state.submit_pending_steers_after_interrupt);
    }
}
