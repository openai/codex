//! Input queue restore and thread-input snapshot behavior for `ChatWidget`.

use std::collections::HashSet;
use std::collections::VecDeque;

use codex_protocol::models::local_image_label_text;

use crate::bottom_pane::CommandPrefixHandling;
use crate::bottom_pane::ComposerDraftSnapshot;
use crate::bottom_pane::KillBufferSnapshot;
use crate::bottom_pane::PickerUsage;
use crate::bottom_pane::prompt_args::parse_slash_name;
use crate::bottom_pane::slash_commands::builtin_command_name;

use super::user_messages::remap_colliding_paste_placeholders;
use super::*;

impl ChatWidget {
    pub(crate) fn picker_usage_mut(&mut self) -> &mut PickerUsage {
        self.bottom_pane.picker_usage_mut()
    }

    pub(crate) fn take_kill_buffer_snapshot(&mut self) -> KillBufferSnapshot {
        self.bottom_pane.take_kill_buffer_snapshot()
    }

    pub(crate) fn restore_kill_buffer_snapshot(&mut self, snapshot: KillBufferSnapshot) {
        self.bottom_pane.restore_kill_buffer_snapshot(snapshot);
    }

    pub(crate) fn composer_draft_snapshot(&mut self) -> ComposerDraftSnapshot {
        self.flush_pending_composer_input();
        let mut draft = self.bottom_pane.composer_draft_snapshot();
        // This snapshot comes from an active host, where disabled shell commands
        // also mean a leading bang was entered literally.
        draft
            .command_prefix
            .get_or_insert(CommandPrefixHandling::NO_SHELL);
        draft
    }

    /// Continue an active Cloud-switch draft without undoing an accepted Vim Escape.
    pub(crate) fn restore_cloud_switch_draft(&mut self, draft: ComposerDraftSnapshot) {
        let continue_vim_normal_mode = draft.vim_normal_mode;
        self.restore_startup_draft(draft);
        if continue_vim_normal_mode {
            self.bottom_pane.set_vim_enabled(/*enabled*/ true);
        }
    }

    /// Restore the exact draft entered before the fully initialized composer became available.
    pub(crate) fn restore_startup_draft(&mut self, draft: ComposerDraftSnapshot) {
        self.bottom_pane
            .inherit_startup_sparkle(draft.sparkle_draft);
        let existing_draft = self.bottom_pane.composer_draft_snapshot();
        let existing_cursor = existing_draft.cursor;
        let existing_message = UserMessage {
            text: existing_draft.text,
            text_elements: existing_draft.text_elements,
            local_images: existing_draft.local_images,
            remote_image_urls: existing_draft.remote_image_urls,
            mention_bindings: existing_draft.mention_bindings,
        };
        let existing_has_content =
            !self.bottom_pane.composer_is_empty() || !existing_draft.pending_pastes.is_empty();

        let startup_message = UserMessage {
            text: draft.text,
            text_elements: draft.text_elements,
            local_images: draft.local_images,
            remote_image_urls: draft.remote_image_urls,
            mention_bindings: draft.mention_bindings,
        };
        let startup_has_content = !startup_message.text.is_empty()
            || !startup_message.local_images.is_empty()
            || !startup_message.remote_image_urls.is_empty()
            || !draft.pending_pastes.is_empty();
        let startup_undo = (startup_has_content && !self.local_settings.tui.vim_mode_default)
            .then(|| self.bottom_pane.startup_undo_draft())
            .flatten();

        let cursor = if existing_has_content && startup_has_content {
            let mut used_paste_placeholders = HashSet::new();
            let (existing_message, mut pending_pastes) = remap_colliding_paste_placeholders(
                existing_message,
                existing_draft.pending_pastes,
                &mut used_paste_placeholders,
            );
            let startup_offset = existing_message.text.len().saturating_add(1);
            let preceding_text_element = startup_message
                .text_elements
                .iter()
                .enumerate()
                .take_while(|(_, element)| element.byte_range.end <= draft.cursor)
                .last()
                .map(|(index, element)| (index, element.byte_range.end));
            let (startup_message, startup_pending_pastes) = remap_colliding_paste_placeholders(
                startup_message,
                draft.pending_pastes,
                &mut used_paste_placeholders,
            );
            let cursor_adjustment = preceding_text_element.map_or(0, |(index, original_end)| {
                startup_message.text_elements[index]
                    .byte_range
                    .end
                    .saturating_sub(original_end)
            });
            pending_pastes.extend(startup_pending_pastes);
            self.restore_composer_state(ThreadComposerState {
                command_prefix: existing_draft.command_prefix.unwrap_or_default(),
                ..Self::composer_state_from_user_message(
                    merge_user_messages(vec![existing_message, startup_message]),
                    pending_pastes,
                )
            });
            startup_offset
                .saturating_add(draft.cursor)
                .saturating_add(cursor_adjustment)
        } else if existing_has_content || !startup_has_content {
            existing_cursor
        } else {
            self.restore_composer_state(ThreadComposerState {
                command_prefix: draft.command_prefix.unwrap_or_default(),
                ..Self::composer_state_from_user_message(startup_message, draft.pending_pastes)
            });
            draft.cursor
        };
        if let Some(destination) = startup_undo {
            self.bottom_pane.record_startup_undo(destination);
        }
        self.bottom_pane.set_composer_cursor(cursor);
        self.bottom_pane.restore_startup_composer_state(
            draft.last_composer_activity_at,
            draft.startup_local_history,
        );
        if startup_has_content && self.local_settings.tui.vim_mode_default {
            self.bottom_pane.enable_vim_in_insert_mode();
        }
        crate::startup_recovery::handed_off(|| self.bottom_pane.composer_recovery_snapshot());
    }

    /// Includes protected prompts deferred by streaming or the typing idle timer.
    pub(crate) fn has_pending_protected_request(&self) -> bool {
        self.bottom_pane.has_delayed_prompt() || self.interrupts.has_pending_prompt()
    }

    /// Transfer startup input only after protected views and required sandbox setup finish.
    pub(crate) fn restore_startup_draft_when_ready(
        &mut self,
        pending_draft: &mut Option<ComposerDraftSnapshot>,
    ) {
        if let Some(draft) = pending_draft.as_ref() {
            self.bottom_pane
                .inherit_startup_sparkle(draft.sparkle_draft);
        }
        if self.has_active_view()
            || self
                .bottom_pane
                .questions
                .as_ref()
                .is_some_and(|q| q.expanded)
            || self.has_pending_protected_request()
            || !self.bottom_pane.composer_input_enabled()
        {
            return;
        }
        #[cfg(any(target_os = "windows", test))]
        if self.windows_sandbox_host == crate::app::WindowsSandboxHost::Local
            && (self.windows_sandbox_local_server
                && self.windows_sandbox_config.requirements.is_none()
                || self.elevated_windows_sandbox_setup_required())
        {
            return;
        }
        if let Some(draft) = pending_draft.take() {
            self.restore_startup_draft(draft);
        }
    }

    pub(crate) fn set_initial_user_message_submit_suppressed(&mut self, suppressed: bool) {
        self.suppress_initial_user_message_submit = suppressed;
    }

    pub(crate) fn submit_initial_user_message_if_pending(&mut self) {
        if self.suppress_initial_user_message_submit
            || self.input_queue.rate_limit_recovery_pending
            || self.daybreak_refresh_pending
        {
            return;
        }
        #[cfg(any(target_os = "windows", test))]
        if self.windows_sandbox_local_server
            && self.windows_sandbox_host != crate::app::WindowsSandboxHost::Remote
            && self.windows_sandbox_config.requirements.is_none()
        {
            return;
        }
        #[cfg(any(target_os = "windows", test))]
        if self.windows_sandbox_host == crate::app::WindowsSandboxHost::Local
            && self.elevated_windows_sandbox_setup_required()
        {
            return;
        }
        #[cfg(any(target_os = "windows", test))]
        if matches!(
            self.windows_sandbox_host,
            crate::app::WindowsSandboxHost::Mixed | crate::app::WindowsSandboxHost::Unknown
        ) && self.elevated_windows_sandbox_setup_required()
        {
            if let Some(user_message) = self.initial_user_message.take() {
                self.restore_user_message_to_composer(user_message);
            }
            return;
        }
        if self.blocks_direct_input {
            if let Some(user_message) = self.initial_user_message.take() {
                self.restore_user_message_to_composer(user_message);
            }
            return;
        }
        self.dispatch_initial_user_message(self.cloud_connection_pending());
    }

    pub(crate) fn dispatch_initial_user_message(&mut self, queue: bool) {
        if let Some(user_message) = self.initial_user_message.take() {
            // Command-line input bypasses the composer, which normally records local recall.
            let mut entry = HistoryEntry {
                text: user_message.text.clone(),
                text_elements: user_message.text_elements.clone(),
                local_image_paths: user_message
                    .local_images
                    .iter()
                    .map(|image| image.path.clone())
                    .collect(),
                remote_image_urls: user_message.remote_image_urls.clone(),
                mention_bindings: user_message.mention_bindings.clone(),
                pending_pastes: Vec::new(),
            };
            // CLI images have no composer elements. Give recalled attachments owned placeholders
            // so the composer retains them when the user submits the recalled prompt again.
            for index in 0..entry.local_image_paths.len() {
                let placeholder = local_image_label_text(entry.remote_image_urls.len() + index + 1);
                if entry
                    .text_elements
                    .iter()
                    .any(|element| element.placeholder(&entry.text) == Some(placeholder.as_str()))
                {
                    continue;
                }
                if !entry.text.is_empty() {
                    entry.text.push(' ');
                }
                let start = entry.text.len();
                entry.text.push_str(&placeholder);
                entry.text_elements.push(TextElement::new(
                    (start..entry.text.len()).into(),
                    Some(placeholder),
                ));
            }
            if queue {
                self.bottom_pane.record_local_user_message_history(entry);
                self.input_queue
                    .queued_user_messages
                    .push_front(QueuedUserMessage {
                        source: UserMessageSource::StartupPrompt,
                        ..user_message.into()
                    });
                self.input_queue
                    .queued_user_message_history_records
                    .push_front(UserMessageHistoryRecord::UserMessageText);
                self.refresh_pending_input_preview();
                return;
            }
            if self.submit_prompt(user_message, UserMessageSource::StartupPrompt) {
                self.bottom_pane.record_local_user_message_history(entry);
            }
        }
    }

    pub(super) fn pop_next_queued_user_message(
        &mut self,
    ) -> Option<(QueuedUserMessage, UserMessageHistoryRecord)> {
        // A remote reply may have arrived before the local steer was rejected or restored.
        self.prune_recovered_answers();
        if self.input_queue.rejected_steers_queue.is_empty() {
            let queue = &mut self.input_queue;
            let message = queue.queued_user_messages.pop_front()?;
            let mut next_history = || {
                queue
                    .queued_user_message_history_records
                    .pop_front()
                    .unwrap_or(UserMessageHistoryRecord::UserMessageText)
            };
            let history = next_history();
            let MessageDelivery::RetrySteer {
                turn_id,
                ready: true,
                ..
            } = &message.delivery
            else {
                return Some((message, history));
            };
            // Merge only at dispatch: until now each steer could still receive its own echo.
            let count = queue.queued_user_messages.iter().take_while(|row| {
                matches!(&row.delivery, MessageDelivery::RetrySteer { turn_id: id, ready: true, .. } if id == turn_id)
            }).count();
            let mut messages = vec![(message.into_user_message(), history)];
            for row in queue.queued_user_messages.drain(..count) {
                messages.push((row.into_user_message(), next_history()));
            }
            let (message, history) = merge_user_messages_with_history_record(messages);
            Some((message.into(), history))
        } else {
            // Reply envelopes must remain separate messages so other clients can read them.
            let count = self
                .input_queue
                .rejected_steers_queue
                .iter()
                .position(|message| crate::async_question_reply::parse(&message.text).is_some())
                .map(|index| index.max(/*other*/ 1))
                .unwrap_or(self.input_queue.rejected_steers_queue.len());
            let rejected_messages = self
                .input_queue
                .rejected_steers_queue
                .drain(..count)
                .collect::<Vec<_>>();
            let sources = self
                .input_queue
                .rejected_steer_sources
                .drain(..count.min(self.input_queue.rejected_steer_sources.len()))
                .collect::<Vec<_>>();
            let source = if !rejected_messages.is_empty()
                && sources.len() == rejected_messages.len()
                && sources
                    .iter()
                    .all(|source| *source == UserMessageSource::QuestionAnswer)
            {
                UserMessageSource::QuestionAnswer
            } else {
                UserMessageSource::Prompt
            };
            let mut history_records = self
                .input_queue
                .rejected_steer_history_records
                .drain(..count.min(self.input_queue.rejected_steer_history_records.len()))
                .collect::<Vec<_>>();
            history_records.resize(
                rejected_messages.len(),
                UserMessageHistoryRecord::UserMessageText,
            );
            let (message, history_record) = merge_user_messages_with_history_record(
                rejected_messages
                    .into_iter()
                    .zip(history_records)
                    .collect::<Vec<_>>(),
            );
            Some((
                QueuedUserMessage {
                    source,
                    ..QueuedUserMessage::from(message)
                },
                history_record,
            ))
        }
    }

    pub(super) fn pop_latest_queued_composer_state(&mut self) -> Option<ThreadComposerState> {
        if let Some(queued) = self.input_queue.queued_user_messages.pop_back() {
            self.input_queue.recovered_queue &= self.input_queue.has_queued_follow_up_messages()
                || !self.input_queue.pending_steers.is_empty();
            let history_record = self
                .input_queue
                .queued_user_message_history_records
                .pop_back()
                .unwrap_or(UserMessageHistoryRecord::UserMessageText);
            let literal = queued.has_literal_prefix_on_recall();
            let message = user_message_for_restore(queued.user_message, &history_record);
            Some(ThreadComposerState {
                command_prefix: CommandPrefixHandling::for_recall(&message.text, literal),
                ..Self::composer_state_from_user_message(message, queued.pending_pastes)
            })
        } else {
            let user_message = self.input_queue.rejected_steers_queue.pop_back()?;
            self.input_queue.rejected_steer_sources.pop_back();
            self.input_queue.recovered_queue &= self.input_queue.has_queued_follow_up_messages()
                || !self.input_queue.pending_steers.is_empty();
            let history_record = self
                .input_queue
                .rejected_steer_history_records
                .pop_back()
                .unwrap_or(UserMessageHistoryRecord::UserMessageText);
            Some(Self::composer_state_from_user_message(
                user_message_for_restore(user_message, &history_record),
                Vec::new(),
            ))
        }
    }

    pub(super) fn enqueue_rejected_steer(&mut self) -> bool {
        self.enqueue_rejected_steer_by_id(/*client_id*/ None)
    }

    pub(super) fn enqueue_rejected_steer_by_id(&mut self, client_id: Option<&str>) -> bool {
        let pending = match client_id {
            Some(id) => self.take_submitted_message(id),
            None => self
                .input_queue
                .pending_steers
                .pop_front()
                .map(|p| (p.user_message, p.history_record, p.source)),
        };
        let Some((message, history, source)) = pending else {
            tracing::warn!(
                "received active-turn-not-steerable error without a matching pending steer"
            );
            return false;
        };
        self.input_queue.rejected_steers_queue.push_back(message);
        self.input_queue.rejected_steer_sources.push_back(source);
        self.input_queue
            .rejected_steer_history_records
            .push_back(history);
        // A sibling may have been confirmed while this batch was still in flight.
        if source == UserMessageSource::QuestionAnswer {
            self.prune_recovered_answers();
        }
        self.refresh_pending_input_preview();
        self.update_task_running_state();
        true
    }

    /// Handle a turn aborted due to user interrupt (Esc), budget exhaustion,
    /// or review completion.
    /// When there are queued user messages, restore them into the composer
    /// separated by newlines rather than auto-submitting the next one.
    pub(super) fn on_interrupted_server_turn(&mut self, reason: TurnAbortReason, turn_id: &str) {
        if self.cloud_connection_pending() && self.thread_usage.replaying_turn_completion {
            self.finalize_turn();
            self.show_interrupt(reason, Some(turn_id), /*steer_notice*/ None);
            return;
        }
        let queue = &mut self.input_queue;
        // Recovery for the interrupted turn must leave other admitted steers and
        // unresolved submissions alone until their own events arrive.
        let (held, interrupted): (VecDeque<_>, _) = std::mem::take(&mut queue.pending_steers)
            .into_iter()
            .partition(|steer| {
                let other_turn = steer
                    .admitted_turn_id
                    .as_deref()
                    .is_some_and(|id| id != turn_id);
                steer.needs_confirmation || other_turn
            });
        queue.pending_steers = interrupted;
        let mut unconfirmed = Vec::new();
        if queue.has_unconfirmed_messages() {
            let history = std::mem::take(&mut queue.queued_user_message_history_records);
            for (message, record) in std::mem::take(&mut queue.queued_user_messages)
                .into_iter()
                .zip(
                    history
                        .into_iter()
                        .chain(std::iter::repeat(UserMessageHistoryRecord::UserMessageText)),
                )
            {
                if message.is_unconfirmed() {
                    unconfirmed.push((message, record));
                } else {
                    queue.queued_user_messages.push_back(message);
                    queue.queued_user_message_history_records.push_back(record);
                }
            }
        }
        let has_outstanding_input = !held.is_empty() || !unconfirmed.is_empty();
        self.on_interrupted_turn_with_id(reason, Some(turn_id), has_outstanding_input);
        self.input_queue.pending_steers.extend(held);
        for (message, record) in unconfirmed {
            self.input_queue.queued_user_messages.push_back(message);
            self.input_queue
                .queued_user_message_history_records
                .push_back(record);
        }
        self.input_queue.recovered_queue &= self.input_queue.has_queued_follow_up_messages()
            || !self.input_queue.pending_steers.is_empty();
        self.refresh_pending_input_preview();
    }

    #[cfg(test)]
    pub(super) fn on_interrupted_turn(&mut self, reason: TurnAbortReason) {
        self.on_interrupted_turn_with_id(
            reason, /*turn_id*/ None, /*has_outstanding_input*/ false,
        );
    }

    fn on_interrupted_turn_with_id(
        &mut self,
        reason: TurnAbortReason,
        turn_id: Option<&str>,
        has_outstanding_input: bool,
    ) {
        self.requeue_image_submission();
        // Finalize, log a gentle prompt, and clear running state.
        self.finalize_turn();
        // Cancellation means idle in the program-status protocol, not a failed task.
        if reason == TurnAbortReason::Interrupted {
            self.status_state.program_status_after_turn =
                crate::terminal_program_status::ProgramStatus::Idle;
        }
        let retry_requested =
            std::mem::take(&mut self.input_queue.submit_pending_steers_after_interrupt);
        if retry_requested && self.is_archived_view() {
            // Keep the original steer records for recovery instead of retrying in read-only mode.
            self.request_redraw();
            return;
        }
        // A receipt can arrive between Esc and the interruption.
        let retry = retry_requested && !self.input_queue.pending_steers.is_empty();
        let steer_notice = if retry {
            Some("Model interrupted to submit steer instructions.")
        } else if !retry_requested || reason == TurnAbortReason::BudgetLimited {
            None
        } else if has_outstanding_input || self.turn_lifecycle.admitted_turn_id.is_some() {
            Some("Interrupted.")
        } else {
            Some("Interrupted. Send a follow-up to continue.")
        };
        self.show_interrupt(reason, turn_id, steer_notice);
        self.recover_interrupted_input(retry);
    }

    fn show_interrupt(
        &mut self,
        reason: TurnAbortReason,
        turn_id: Option<&str>,
        steer_notice: Option<&str>,
    ) {
        if self.interrupted_turn_notice_mode != InterruptedTurnNoticeMode::Suppress {
            if let Some(message) = steer_notice
                && !self.thread_stream_disconnected
            {
                self.add_to_history(history_cell::new_info_event(
                    message.to_owned(),
                    /*hint*/ None,
                ));
            } else {
                match reason {
                    TurnAbortReason::BudgetLimited => {
                        self.add_to_history(history_cell::new_error_event(
                            "Goal budget reached - the turn was stopped.".to_string(),
                        ))
                    }
                    TurnAbortReason::Interrupted => self.add_to_history(
                        history_cell::InterruptionNotice(turn_id.map(str::to_owned)),
                    ),
                }
            }
        }
    }

    fn recover_interrupted_input(&mut self, retry: bool) {
        // The server has already discarded pending input by the time the
        // interrupted turn reaches the UI, so any unacknowledged steers still
        // tracked here must be restored locally instead of waiting for a later commit.
        if self.thread_stream_disconnected && self.thread_usage.replaying_turn_completion {
            // Input queued during the outage belongs to the next turn.
            return;
        }
        // Only the interrupted turn's steers are here. A remote answer can
        // arrive after submission but before the server discards the steer.
        if (!retry || self.thread_stream_disconnected)
            && let Some(questions) = &self.bottom_pane.questions
        {
            self.input_queue.pending_steers.retain_mut(|steer| {
                steer.source != UserMessageSource::QuestionAnswer
                    || !questions.prune_settled_answers(&mut steer.user_message.text)
            });
        }
        if !retry && self.protects_cloud_draft() {
            while let Some(steer) = self.input_queue.pending_steers.back() {
                let id = steer.client_id.clone();
                self.hold_unconfirmed_user_message(&id);
            }
            self.input_queue.recovered_queue |= self.has_queued_follow_up_messages();
            return;
        }
        if self.thread_stream_disconnected {
            // A live interruption in the catch-up stream only settles steers for its
            // turn. Leave outage-queued follow-ups for the reconnect marker.
            if !self.input_queue.pending_steers.is_empty() {
                let interrupted = self
                    .input_queue
                    .pending_steers
                    .drain(..)
                    .map(|steer| {
                        user_message_for_restore(steer.user_message, &steer.history_record)
                    })
                    .collect();
                self.restore_user_message_to_composer(merge_user_messages(interrupted));
            }
        } else if retry {
            let defer_retry = self.cloud_connection_pending()
                || self.input_queue.resume_handoff.strong_count() > 0
                || !self.app_event_tx.view_focused()
                || matches!(
                    self.pending_cloud_status,
                    Some(PendingCloudStatus::CheckingIdle(..))
                );
            let pending_steers = self
                .input_queue
                .pending_steers
                .drain(..)
                .collect::<Vec<_>>();
            if pending_steers
                .iter()
                .any(|pending| pending.source == UserMessageSource::QuestionAnswer)
            {
                // Keep answers intact when an interrupt retries uncommitted input.
                for pending in pending_steers {
                    self.input_queue
                        .rejected_steers_queue
                        .push_back(pending.user_message);
                    self.input_queue
                        .rejected_steer_sources
                        .push_back(pending.source);
                    self.input_queue
                        .rejected_steer_history_records
                        .push_back(pending.history_record);
                }
                // Retry steers only. Receipts may leave just unrelated queued follow-ups.
                self.prune_recovered_answers();
                if !defer_retry
                    && !self.input_queue.rejected_steers_queue.is_empty()
                    && let Some((message, history_record)) = self.pop_next_queued_user_message()
                {
                    let source = message.source;
                    self.submit_user_message_with_history_and_shell_escape_policy(
                        message.into_user_message(),
                        history_record,
                        ShellEscapePolicy::Allow,
                        source,
                    );
                }
            } else {
                let (user_message, history_record) = merge_user_messages_with_history_record(
                    pending_steers
                        .into_iter()
                        .map(|pending| (pending.user_message, pending.history_record))
                        .collect(),
                );
                if defer_retry {
                    // Keep the retry ahead of follow-ups until this editor can send again.
                    self.input_queue
                        .queued_user_messages
                        .push_front(user_message.into());
                    self.input_queue
                        .queued_user_message_history_records
                        .push_front(history_record);
                } else {
                    self.submit_user_message_with_history_and_shell_escape_policy(
                        user_message,
                        history_record,
                        ShellEscapePolicy::Allow,
                        UserMessageSource::Prompt,
                    );
                }
            }
        } else if let Some(combined) = self.drain_pending_messages_for_restore() {
            self.restore_composer_state(combined);
        }
        self.refresh_pending_input_preview();
        self.request_redraw();
    }

    pub(crate) fn needs_cloud_receipt_scan(&self) -> bool {
        !self.input_queue.pending_steers.is_empty() || self.cloud_steer_turns().next().is_some()
    }

    pub(crate) fn cloud_steer_turns(&self) -> impl Iterator<Item = &str> {
        // Esc may request a retry while the history read is in flight.
        self.input_queue
            .pending_steers
            .iter()
            .filter_map(|steer| steer.admitted_turn_id.as_deref())
            .chain(
                self.input_queue
                    .queued_user_messages
                    .iter()
                    .filter_map(QueuedUserMessage::steer_turn_id),
            )
    }

    pub(super) fn hold_cloud_steer_retry(&mut self, turn: &str, receipt: Option<&str>) {
        for message in &mut self.input_queue.queued_user_messages {
            if let MessageDelivery::HeldSteer { turn_id, client_id }
            | MessageDelivery::RetrySteer {
                turn_id, client_id, ..
            } = &message.delivery
                && turn_id == turn
                && receipt.is_none_or(|id| id == client_id)
            {
                // A legacy row may be this steer. Only an exact receipt can retire it.
                message.legacy_steer_turn = Some(turn.to_owned());
                message.delivery = MessageDelivery::Unconfirmed(Some(client_id.clone()));
            }
        }
        // A legacy echo cannot distinguish a recovered steer from a fresh copy.
        // Keep both IDs out of Esc retries. Distinct fresh input can still match by content.
        while receipt.is_none()
            && self.thread_params_mode == crate::ThreadParamsMode::Cloud
            && let Some(pending) = self.input_queue.pending_steers.iter().rfind(|pending| {
                pending.admitted_turn_id.as_deref() == Some(turn)
                    && (pending.needs_confirmation
                        || self.input_queue.queued_user_messages.iter().any(|held| {
                            held.legacy_steer_turn.as_deref() == Some(turn)
                                && held.user_message.text == pending.user_message.text
                        }))
            })
        {
            let id = pending.client_id.clone();
            self.hold_unconfirmed_user_message(&id);
            if let Some(held) = self.input_queue.queued_user_messages.front_mut() {
                held.legacy_steer_turn = Some(turn.to_owned());
            }
        }
    }

    /// Preserve normal interrupt behavior if history supplies the terminal event.
    pub(crate) fn record_cloud_interrupt(&mut self, turn_id: &str) {
        if self.cloud_connection_pending() {
            // Only steers marked by the original interrupt may retry after replay.
            self.input_queue.submit_pending_steers_after_interrupt = false;
            self.input_queue.recovered_queue |= !self.input_queue.rejected_steers_queue.is_empty();
        }
        let retry = self.input_queue.submit_pending_steers_after_interrupt;
        if retry {
            for steer in &mut self.input_queue.pending_steers {
                if !steer.needs_confirmation
                    && steer.admitted_turn_id.as_deref() == Some(turn_id)
                    && steer.source != UserMessageSource::QuestionAnswer
                {
                    steer.retry_on_interrupt = true;
                }
            }
        }
        let id: std::sync::Arc<str> = turn_id.into();
        for message in &mut self.input_queue.queued_user_messages {
            if message.source == UserMessageSource::QuestionAnswer {
                continue;
            }
            match &mut message.delivery {
                MessageDelivery::HeldSteer {
                    turn_id: admitted,
                    client_id,
                } if retry && admitted == turn_id => {
                    message.delivery = MessageDelivery::RetrySteer {
                        turn_id: admitted.clone(),
                        client_id: client_id.clone(),
                        ready: false,
                    };
                }
                MessageDelivery::RestoreIfInterrupted(ids) if retry => {
                    ids.retain(|old| *old != id);
                    if ids.is_empty() {
                        message.delivery = MessageDelivery::Unsent;
                    }
                }
                MessageDelivery::RestoreIfInterrupted(ids) if !ids.contains(&id) => {
                    ids.push(id.clone());
                }
                MessageDelivery::Unsent if !retry => {
                    message.delivery = MessageDelivery::RestoreIfInterrupted(vec![id.clone()]);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn restore_interrupted_cloud_queue<'a>(
        &mut self,
        turns: impl IntoIterator<Item = &'a codex_app_server_protocol::Turn> + Clone,
    ) {
        let pending = self.cloud_connection_pending();
        let restore = |message: &QueuedUserMessage| {
            let MessageDelivery::RestoreIfInterrupted(ids) = &message.delivery else {
                return false;
            };
            turns.clone().into_iter().any(|turn| {
                turn.status == codex_app_server_protocol::TurnStatus::Interrupted
                    && ids.iter().any(|id| turn.id == id.as_ref())
            })
        };
        if (!pending || self.composer_is_empty())
            && self.input_queue.queued_user_messages.iter().any(restore)
            && let Some(combined) = self.drain_queued_messages_for_restore(Vec::new(), restore)
        {
            self.restore_composer_state(combined);
            self.refresh_pending_input_preview();
        }
        if pending {
            // A live draft or unknown outcome means the user needs to review the queue.
            use codex_app_server_protocol::TurnStatus::Completed;
            use codex_app_server_protocol::TurnStatus::Failed;
            let settled = |id: &Arc<str>| {
                let mut history = turns.clone().into_iter();
                history.any(|t| t.id == id.as_ref() && matches!(t.status, Completed | Failed))
            };
            let queue = &mut self.input_queue;
            queue.recovered_queue |= queue.queued_user_messages.iter().any(|m|
                restore(m) || matches!(&m.delivery, MessageDelivery::RestoreIfInterrupted(ids) if !ids.iter().all(settled))
            );
        }
    }

    /// Merge pending steers, queued drafts, and the current composer state into a single message.
    ///
    /// Each pending message numbers attachments from `[Image #1]` relative to its own remote
    /// images. When we concatenate multiple messages after interrupt, we must renumber local-image
    /// placeholders in a stable order and rebase text element byte ranges so the restored composer
    /// state stays aligned with the merged attachment list. Returns `None` when there is nothing to
    /// restore.
    fn drain_pending_messages_for_restore(&mut self) -> Option<ThreadComposerState> {
        if self.input_queue.pending_steers.is_empty() && !self.has_queued_follow_up_messages() {
            return None;
        }

        let rejected_messages = self
            .input_queue
            .rejected_steers_queue
            .drain(..)
            .collect::<Vec<_>>();
        self.input_queue.rejected_steer_sources.clear();
        let mut rejected_history_records = self
            .input_queue
            .rejected_steer_history_records
            .drain(..)
            .collect::<Vec<_>>();
        rejected_history_records.resize(
            rejected_messages.len(),
            UserMessageHistoryRecord::UserMessageText,
        );
        let mut to_merge: Vec<UserMessage> = rejected_messages
            .into_iter()
            .zip(rejected_history_records.iter())
            .map(|(message, history_record)| user_message_for_restore(message, history_record))
            .collect();
        to_merge.extend(
            self.input_queue
                .pending_steers
                .drain(..)
                .map(|steer| user_message_for_restore(steer.user_message, &steer.history_record)),
        );
        self.drain_queued_messages_for_restore(to_merge, |_| true)
    }

    fn drain_queued_messages_for_restore(
        &mut self,
        mut to_merge: Vec<UserMessage>,
        restore: impl Fn(&QueuedUserMessage) -> bool,
    ) -> Option<ThreadComposerState> {
        let messages = std::mem::take(&mut self.input_queue.queued_user_messages);
        let mut records = std::mem::take(&mut self.input_queue.queued_user_message_history_records);
        let combining = messages.len() > 1 || !to_merge.is_empty() || !self.composer_is_empty();
        let mut literal = false;
        let mut pending_pastes = Vec::new();
        let mut used_paste_placeholders = HashSet::new();
        for message in messages {
            let record = records
                .pop_front()
                .unwrap_or(UserMessageHistoryRecord::UserMessageText);
            // Merging a command with a separate draft can consume the draft as arguments.
            let restoring = restore(&message);
            let hold_command = restoring
                && combining
                && message.action == QueuedInputAction::ParseSlash
                && parse_slash_name(&message.text).is_some_and(|(name, args, _)| {
                    builtin_command_name(name).is_some_and(|cmd| {
                        cmd.queues_during_task() && (args.is_empty() || cmd.supports_inline_args())
                    })
                });
            self.input_queue.recovered_queue |= hold_command;
            if !restoring || hold_command {
                self.input_queue.queued_user_messages.push_back(message);
                self.input_queue
                    .queued_user_message_history_records
                    .push_back(record);
                continue;
            }
            if to_merge.is_empty() {
                literal = message.has_literal_prefix_on_recall();
            }
            let (message, message_pastes) = remap_colliding_paste_placeholders(
                user_message_for_restore(message.user_message, &record),
                message.pending_pastes,
                &mut used_paste_placeholders,
            );
            pending_pastes.extend(message_pastes);
            to_merge.push(message);
        }
        self.input_queue.recovered_queue &= self.input_queue.has_queued_follow_up_messages();
        if to_merge.is_empty() {
            return None;
        }
        // The main draft may still have a buffered keystroke when the turn stops.
        let composer = self.bottom_pane.composer_recovery_snapshot();
        let composer_pending_pastes = composer.pending_pastes;
        let existing_message = UserMessage {
            text: composer.text,
            text_elements: composer.text_elements,
            local_images: composer.local_images,
            remote_image_urls: composer.remote_image_urls,
            mention_bindings: composer.mention_bindings,
        };

        let has_existing_message = !existing_message.text.is_empty()
            || !existing_message.local_images.is_empty()
            || !existing_message.remote_image_urls.is_empty();
        if has_existing_message {
            let (existing_message, composer_pending_pastes) = remap_colliding_paste_placeholders(
                existing_message,
                composer_pending_pastes,
                &mut used_paste_placeholders,
            );
            to_merge.push(existing_message);
            pending_pastes.extend(composer_pending_pastes);
        }

        let message = merge_user_messages(to_merge);
        Some(ThreadComposerState {
            command_prefix: CommandPrefixHandling::for_recall(&message.text, literal),
            ..Self::composer_state_from_user_message(message, pending_pastes)
        })
    }

    pub(crate) fn restore_user_message_to_composer(&mut self, user_message: UserMessage) {
        self.restore_composer_state(self.composer_state_with_user_message(user_message));
    }

    pub(super) fn restore_user_message_with_shell_policy(
        &mut self,
        user_message: UserMessage,
        shell_escape_policy: ShellEscapePolicy,
    ) {
        let mut composer = self.composer_state_with_user_message(user_message);
        if shell_escape_policy == ShellEscapePolicy::Disallow {
            composer.command_prefix = CommandPrefixHandling::NO_SHELL;
        }
        self.restore_composer_state(composer);
    }

    pub(super) fn composer_state_with_user_message(
        &self,
        user_message: UserMessage,
    ) -> ThreadComposerState {
        let draft = self.bottom_pane.composer_draft_snapshot();
        let pending_pastes = draft.pending_pastes;
        let draft_message = UserMessage {
            text: draft.text,
            text_elements: draft.text_elements,
            local_images: draft.local_images,
            remote_image_urls: draft.remote_image_urls,
            mention_bindings: draft.mention_bindings,
        };
        let mut messages = vec![user_message];
        if !draft_message.text.is_empty()
            || !draft_message.local_images.is_empty()
            || !draft_message.remote_image_urls.is_empty()
        {
            messages.push(draft_message);
        }
        let mut state =
            Self::composer_state_from_user_message(merge_user_messages(messages), pending_pastes);
        if crate::bottom_pane::slash_commands::is_goal_prompt(&state.text) {
            state.command_prefix =
                CommandPrefixHandling::for_recall(&state.text, /*literal*/ true);
        }
        state
    }

    pub(super) fn restore_composer_state(&mut self, composer: ThreadComposerState) {
        let ThreadComposerState {
            text,
            command_prefix,
            disconnected_command,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
            pending_pastes,
        } = composer;
        let local_image_paths = local_images.into_iter().map(|img| img.path).collect();
        self.set_remote_image_urls(remote_image_urls);
        self.bottom_pane.set_composer_text_with_mention_bindings(
            text,
            text_elements,
            local_image_paths,
            mention_bindings,
            command_prefix,
        );
        self.bottom_pane.set_composer_pending_pastes(pending_pastes);
        if let Some(command) = disconnected_command {
            self.bottom_pane.restore_disconnected_command(command);
        }
    }

    fn composer_state_from_user_message(
        user_message: UserMessage,
        pending_pastes: Vec<(String, String)>,
    ) -> ThreadComposerState {
        let UserMessage {
            text,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
        } = user_message;
        ThreadComposerState {
            text,
            command_prefix: CommandPrefixHandling::default(),
            disconnected_command: None,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
            pending_pastes,
        }
    }

    pub(crate) fn capture_thread_input_state(&mut self) -> Option<ThreadInputState> {
        self.cancel_image_submission();
        let draft = self.bottom_pane.composer_recovery_snapshot();
        let composer = ThreadComposerState {
            text: draft.text,
            disconnected_command: self.bottom_pane.disconnected_command_state(),
            // A disabled shell composer also treats a leading bang literally.
            command_prefix: draft
                .command_prefix
                .unwrap_or(CommandPrefixHandling::NO_SHELL),
            text_elements: draft.text_elements,
            local_images: draft.local_images,
            remote_image_urls: draft.remote_image_urls,
            mention_bindings: draft.mention_bindings,
            pending_pastes: draft.pending_pastes,
        };
        let mut queue = self.input_queue.clone();
        let mut prompt = self.safety_buffering_prompt.clone();
        queue.recover_undispatched(&mut prompt, self.safety_buffering_source);
        Some(ThreadInputState {
            provider_error: self.provider_error.clone(),
            questions: self.capture_questions(),
            pending_thread_settings: None,
            initial_user_message: self.initial_user_message.clone(),
            // Task confirmations belong to the resident editor and its login only.
            startup_submission: queue
                .startup_submission
                .filter(|_| !self.has_cloud_task_submission()),
            composer: composer.has_content().then_some(composer),
            safety_buffering_prompt: prompt,
            safety_buffering_source: self.safety_buffering_source,
            pending_steers: queue.pending_steers,
            rejected_steers_queue: queue.rejected_steers_queue,
            rejected_steer_sources: queue.rejected_steer_sources,
            rejected_steer_history_records: queue.rejected_steer_history_records,
            queued_user_messages: queue.queued_user_messages,
            queued_user_message_history_records: queue.queued_user_message_history_records,
            recovered_queue: queue.recovered_queue,
            recovered_answers: queue.recovered_answers,
            reconnect_pending: matches!(
                self.pending_cloud_status,
                Some(PendingCloudStatus::RecoveryFailed)
            ),
            user_turn_pending_start: queue.user_turn_pending_start,
            pending_user_message_client_id: queue.pending_user_message_client_id,
            submit_pending_steers_after_interrupt: queue.submit_pending_steers_after_interrupt,
            current_collaboration_mode: self.current_collaboration_mode.clone(),
            active_collaboration_mask: self.active_collaboration_mask.clone(),
            effort_before_persistent: self.effort_before_persistent.clone(),
            plan_mode_reasoning_effort: self.config.plan_mode_reasoning_effort.clone(),
            status_surface_overrides: self.status_surface_overrides.clone(),
            task_running: self.bottom_pane.is_task_running(),
            agent_turn_running: self.turn_lifecycle.agent_turn_running,
            input_turn_id: self.cloud_input_turn().map(str::to_owned),
        })
    }

    /// Keep the current session's collaboration settings when restoring a saved draft.
    pub(crate) fn update_input_collaboration_mode(
        &self,
        input: &mut ThreadInputState,
        has_resumed_mode: bool,
    ) {
        input.current_collaboration_mode = self.current_collaboration_mode.clone();
        if has_resumed_mode {
            input
                .active_collaboration_mask
                .clone_from(&self.active_collaboration_mask);
        } else if let Some(mask) = input.active_collaboration_mask.as_mut() {
            // Keep the local selection for older servers. Replay reapplies a supplied mode.
            mask.model = Some(self.current_model().to_string());
            mask.reasoning_effort = Some(self.effective_reasoning_effort());
        }
    }

    pub(crate) fn restore_thread_input_state(
        &mut self,
        input_state: Option<ThreadInputState>,
        restore_mode: ThreadInputStateRestoreMode,
    ) {
        let provider_error = input_state
            .as_ref()
            .and_then(|state| state.provider_error.clone());
        let queued = self
            .has_cloud_task_submission()
            .then(|| self.input_queue.startup_submission.take())
            .flatten();
        let preserve_in_flight_turn = restore_mode.preserve_in_flight_turn;
        let restored_task_running = preserve_in_flight_turn
            && (self.bottom_pane.is_task_running()
                || input_state.as_ref().is_some_and(|state| state.task_running));
        let restored_agent_turn_running = preserve_in_flight_turn
            && (self.turn_lifecycle.agent_turn_running
                || input_state
                    .as_ref()
                    .is_some_and(|state| state.agent_turn_running));
        if let Some(input_state) = input_state {
            self.restore_replayed_questions(input_state.questions);
            self.initial_user_message = input_state.initial_user_message;
            self.input_queue.startup_submission = input_state.startup_submission;
            if self.input_queue.startup_submission.is_some() {
                self.show_startup_submission_hint();
            }
            self.input_queue.recovered_queue = input_state.recovered_queue;
            self.input_queue.recovered_answers = input_state.recovered_answers;
            self.current_collaboration_mode = input_state.current_collaboration_mode;
            self.active_collaboration_mask = input_state.active_collaboration_mask;
            self.effort_before_persistent = input_state.effort_before_persistent;
            self.config.plan_mode_reasoning_effort = input_state.plan_mode_reasoning_effort;
            self.restore_status_surface_overrides(input_state.status_surface_overrides);
            self.safety_buffering_prompt = input_state.safety_buffering_prompt;
            self.safety_buffering_source = input_state.safety_buffering_source;
            self.turn_lifecycle
                .restore_running(restored_agent_turn_running, Instant::now());
            self.input_queue.user_turn_pending_start =
                preserve_in_flight_turn && input_state.user_turn_pending_start;
            self.input_queue.pending_user_message_client_id =
                input_state.pending_user_message_client_id;
            self.input_queue.submit_pending_steers_after_interrupt =
                preserve_in_flight_turn && input_state.submit_pending_steers_after_interrupt;
            self.update_collaboration_mode_indicator();
            self.refresh_model_dependent_surfaces();
            // Restore saved input on first mount. Reconciliation must leave a live caret alone.
            if !self.cloud_connection_pending() || self.thread_id.is_none() {
                self.restore_composer_state(input_state.composer.unwrap_or_default());
            }
            let pending_steers = input_state.pending_steers;
            let mut queued_user_messages = input_state.queued_user_messages;
            for message in &mut queued_user_messages {
                if let MessageDelivery::AwaitingDispatch(receipt) = &message.delivery {
                    message.delivery = match receipt.get_or_init(|| None) {
                        Some(id) => MessageDelivery::Unconfirmed(Some(id.clone())),
                        None => {
                            self.input_queue.recovered_queue = true;
                            MessageDelivery::Unsent
                        }
                    };
                }
            }
            let mut queued_user_message_history_records =
                input_state.queued_user_message_history_records;
            if preserve_in_flight_turn {
                self.input_queue.pending_steers = pending_steers;
            } else {
                self.input_queue.pending_steers.clear();
                for pending in pending_steers.into_iter().rev() {
                    queued_user_messages.push_front(QueuedUserMessage {
                        source: pending.source,
                        delivery: if pending.needs_confirmation {
                            MessageDelivery::Unconfirmed(Some(pending.client_id))
                        } else if pending.retry_on_interrupt
                            && let Some(turn_id) = pending.admitted_turn_id
                        {
                            MessageDelivery::RetrySteer {
                                client_id: pending.client_id,
                                turn_id,
                                ready: false,
                            }
                        } else if input_state.reconnect_pending
                            && pending.source != UserMessageSource::QuestionAnswer
                            && let Some(turn_id) = pending.admitted_turn_id
                        {
                            MessageDelivery::HeldSteer {
                                client_id: pending.client_id,
                                turn_id,
                            }
                        } else if input_state.reconnect_pending
                            || pending.admitted_turn_id.is_some()
                        {
                            MessageDelivery::Unconfirmed(Some(pending.client_id))
                        } else {
                            MessageDelivery::Unsent
                        },
                        ..QueuedUserMessage::from(pending.user_message)
                    });
                    queued_user_message_history_records.push_front(pending.history_record);
                }
            }
            self.input_queue.rejected_steers_queue = input_state.rejected_steers_queue;
            self.input_queue.rejected_steer_sources = input_state.rejected_steer_sources;
            self.input_queue.rejected_steer_sources.resize(
                self.input_queue.rejected_steers_queue.len(),
                UserMessageSource::Prompt,
            );
            self.input_queue.rejected_steer_history_records =
                input_state.rejected_steer_history_records;
            self.input_queue.rejected_steer_history_records.resize(
                self.input_queue.rejected_steers_queue.len(),
                UserMessageHistoryRecord::UserMessageText,
            );
            self.input_queue.queued_user_messages = queued_user_messages;
            self.input_queue.queued_user_message_history_records =
                queued_user_message_history_records;
            self.input_queue.queued_user_message_history_records.resize(
                self.input_queue.queued_user_messages.len(),
                UserMessageHistoryRecord::UserMessageText,
            );
        } else {
            self.turn_lifecycle
                .restore_running(/*running*/ false, Instant::now());
            self.safety_buffering_prompt = None;
            self.safety_buffering_source = UserMessageSource::Prompt;
            self.input_queue.clear();
            self.restore_composer_state(Default::default());
        }
        // Replay may already have settled some answers before their local queue was restored.
        self.prune_recovered_answers();
        self.input_queue.recovered_queue &= self.input_queue.has_queued_follow_up_messages()
            || !self.input_queue.pending_steers.is_empty();
        let effort = self.effective_reasoning_effort();
        self.bottom_pane
            .set_active_reasoning_effort_baseline(effort.as_ref());
        self.turn_lifecycle
            .restore_running(self.turn_lifecycle.agent_turn_running, Instant::now());
        self.update_task_running_state();
        if restored_task_running && !self.bottom_pane.is_task_running() {
            self.bottom_pane.set_task_running(/*running*/ true);
            self.refresh_status_surfaces();
        }
        if let Some(queued) = queued {
            self.input_queue.startup_submission = Some(queued);
            self.show_startup_submission_hint();
        }
        if let Some(error) = provider_error {
            self.show_provider_error(error, /*rejected_message_id*/ None);
        }
        self.refresh_pending_input_preview();
        self.request_redraw();
    }

    pub(crate) fn pause_input_for_resume_handoff(&mut self) -> std::sync::Arc<()> {
        let handoff = self
            .input_queue
            .resume_handoff
            .upgrade()
            .unwrap_or_default();
        self.input_queue.resume_handoff = std::sync::Arc::downgrade(&handoff);
        handoff
    }

    pub(crate) fn set_queue_autosend_suppressed(&mut self, suppressed: bool) {
        self.input_queue.suppress_queue_autosend = suppressed;
    }
}
