//! Apply submission receipts and recover draft input by client message ID.
//! Ambiguous delivery stays out of automatic submission until history confirms it.

use super::*;
use crate::app_server_session::user_message_submission::UserMessageAdmission;
use crate::bottom_pane::CommandPrefixHandling;

impl ChatWidget {
    pub(crate) fn has_pending_submission(&self) -> bool {
        self.input_queue.user_turn_pending_start || self.has_undispatched_input()
    }

    pub(crate) fn has_undispatched_input(&self) -> bool {
        let waiting = &self.input_queue.awaiting_dispatch;
        waiting.iter().any(|(_, receipt)| receipt.get().is_none())
    }

    pub(crate) fn accept_user_turn_dispatch(&mut self, client_id: &str) -> bool {
        let waiting = &mut self.input_queue.awaiting_dispatch;
        let Some(index) = waiting.iter().position(|(id, _)| id == client_id) else {
            return false;
        };
        let (id, receipt) = waiting.remove(index);
        receipt.set(Some(id)).is_ok()
    }

    pub(crate) fn user_message_admitted(
        &mut self,
        receipt: UserMessageAdmission,
        turn: &AppCommand,
        client_id: &str,
    ) {
        if let UserMessageAdmission::Started(turn_id)
        | UserMessageAdmission::Steered(turn_id)
        | UserMessageAdmission::StartResponse(turn_id) = &receipt
            && (!matches!(receipt, UserMessageAdmission::StartResponse(_))
                || self.thread_params_mode == crate::ThreadParamsMode::Cloud)
            && (!self.turn_lifecycle.agent_turn_running
                || self.last_turn_id() != Some(turn_id.as_str()))
        {
            self.turn_lifecycle.admitted_turn_id = Some(turn_id.clone());
            self.update_task_running_state();
        }
        match receipt {
            UserMessageAdmission::StartResponse(turn_id) => {
                self.record_safety_buffering_turn(turn_id, turn)
            }
            UserMessageAdmission::Queued(message) => {
                if !self.enqueue_rejected_steer_by_id(Some(client_id)) {
                    self.add_error_message(message);
                }
            }
            UserMessageAdmission::Started(turn_id) => {
                if let Some(pending) = self.input_queue.take_pending_steer(client_id) {
                    let display = user_message_display_for_history(
                        pending.user_message.clone(),
                        &pending.history_record,
                    );
                    self.transcript.cloud_prompt_id = Some(pending.client_id.clone());
                    self.on_user_message_display(display);
                    self.remember_optimistic_user_message(pending.client_id);
                    self.safety_buffering_prompt = Some(pending.user_message);
                    self.safety_buffering_source = pending.source;
                    self.refresh_pending_input_preview();
                }
                self.record_safety_buffering_turn(turn_id, turn);
            }
            // A duplicate identifies the message, but only its history event confirms
            // whether a steer committed. Keep it out of automatic delivery until then.
            UserMessageAdmission::Duplicate => {
                self.hold_unconfirmed_user_message(client_id);
            }
            UserMessageAdmission::Steered(turn_id) => {
                if let Some(pending) = self
                    .input_queue
                    .pending_steers
                    .iter_mut()
                    .find(|pending| pending.client_id == client_id)
                {
                    pending.admitted_turn_id = Some(turn_id);
                } else if let AppCommand::UserTurn { items, .. } = turn
                    && let Some((message, history_record, source)) =
                        self.take_submitted_message(client_id)
                {
                    self.input_queue.pending_steers.push_back(PendingSteer {
                        client_id: client_id.to_string(),
                        admitted_turn_id: Some(turn_id),
                        retry_on_interrupt: false,
                        needs_confirmation: false,
                        optimistically_rendered: true,
                        user_message: message,
                        history_record,
                        source,
                        compare_key: Self::pending_steer_compare_key_from_items(items),
                    });
                }
                if self.input_queue.pending_user_message_client_id.as_deref() == Some(client_id) {
                    self.input_queue.user_turn_pending_start = false;
                    self.input_queue.pending_user_message_client_id = None;
                }
                self.refresh_pending_input_preview();
            }
        }
    }

    pub(super) fn take_submitted_message(
        &mut self,
        client_id: &str,
    ) -> Option<(UserMessage, UserMessageHistoryRecord, UserMessageSource)> {
        self.input_queue.take_submitted_message(
            client_id,
            &mut self.safety_buffering_prompt,
            self.safety_buffering_source,
        )
    }

    pub(crate) fn hold_unconfirmed_user_message(&mut self, client_id: &str) {
        // A later echo confirms the prompt but cannot rule out a missed interruption.
        let queue = &mut self.input_queue;
        queue.recovered_queue |= self.thread_params_mode == crate::ThreadParamsMode::Cloud
            && queue.user_turn_pending_start
            && queue.has_queued_follow_up_messages();
        self.queue_submitted_message(
            client_id,
            MessageDelivery::Unconfirmed(Some(client_id.to_owned())),
        );
    }

    pub(crate) fn is_pending_startup_prompt(&self, client_id: &str) -> bool {
        self.safety_buffering_source == UserMessageSource::StartupPrompt
            && self.input_queue.pending_user_message_client_id.as_deref() == Some(client_id)
    }

    pub(crate) fn requeue_startup_prompt(
        &mut self,
        client_id: &str,
        op: &AppCommand,
        recovering: bool,
    ) -> bool {
        let delivery = MessageDelivery::AwaitingAttachment(Box::new(op.clone()));
        // A permanent loss can move the pending prompt into the paused queue
        // before its definitive pre-admission rejection reaches the widget.
        if self.is_pending_startup_prompt(client_id)
            && let Some(queued) = self.input_queue.queued_user_messages.front_mut()
            && queued.unconfirmed_user_message_id() == Some(client_id)
        {
            queued.delivery = delivery;
            self.input_queue.pending_user_message_client_id = None;
            self.input_queue.pending_user_message_history_record = None;
            self.refresh_pending_input_preview();
            return true;
        }
        recovering && self.queue_submitted_message(client_id, delivery)
    }

    fn queue_submitted_message(&mut self, client_id: &str, delivery: MessageDelivery) -> bool {
        let Some((message, record, source)) = self.take_submitted_message(client_id) else {
            return false;
        };
        self.input_queue
            .queued_user_messages
            .push_front(QueuedUserMessage {
                source,
                delivery,
                ..message.into()
            });
        self.input_queue
            .queued_user_message_history_records
            .push_front(record);
        self.refresh_pending_input_preview();
        self.update_task_running_state();
        true
    }

    pub(crate) fn restore_rejected_user_message(&mut self, client_id: &str, message: String) {
        // Cloud preflight can discard a staged model when the account changes.
        if self.thread_params_mode == crate::ThreadParamsMode::Cloud {
            self.sync_model_commands();
        }
        if self.thread_params_mode == crate::ThreadParamsMode::Cloud
            && !self.composer_is_empty()
            && self.queue_submitted_message(client_id, MessageDelivery::Unsent)
        {
            self.input_queue.recovered_queue = true;
            if let Some(queued) = self.input_queue.queued_user_messages.front_mut() {
                queued.action = QueuedInputAction::Literal;
            }
        } else if let Some((draft, history, _)) = self.take_submitted_message(client_id) {
            // A rejected model turn (e.g. a /side question) is not a shell command on retry.
            let mut composer =
                self.composer_state_with_user_message(user_message_for_restore(draft, &history));
            composer.command_prefix = CommandPrefixHandling::NO_SHELL;
            self.restore_composer_state(composer);
        }
        self.add_error_message(message);
        self.refresh_pending_input_preview();
        self.update_task_running_state();
    }
}
