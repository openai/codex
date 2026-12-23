//! Disconnects preserve input and reconcile confirmed submissions before resuming unsent queues.
//! Unavailable threads retain uncertain prompts in recovered queues before clearing activity.

use super::realtime::RealtimeConversationPhase;
use super::*;
use crate::bottom_pane::RestrictedInputMode;

impl ChatWidget {
    pub(crate) const RECONNECT_VIEW_ID: &str = "reconnect";
    pub(crate) const RECONNECT_DISCARD_VIEW_ID: &str = "reconnect-discard";

    /// Select the destination on its own widget before its app-server session is available.
    pub(crate) fn begin_cloud_connection(&mut self, id: ThreadId, thread_name: Option<String>) {
        self.pending_cloud_thread = Some(id);
        self.thread_name = thread_name;
        self.set_composer_restricted_input_mode(/*mode*/ None);
        if self.has_cloud_task_submission() {
            self.show_startup_submission_hint();
        } else {
            let hint = ("Connecting to Cloud…".into(), String::new());
            self.set_footer_hint_override(Some(vec![hint]));
        }
    }

    /// Release this editor only after the worker acknowledges the exact conversation.
    pub(crate) fn finish_cloud_connection(&mut self, thread_id: ThreadId) {
        if self.pending_cloud_thread == Some(thread_id) && self.thread_id == Some(thread_id) {
            self.review_recovered_question_answers();
            let writable = !self.read_only_history && !self.is_read_only_view();
            if let Some(editor) = &mut self.bottom_pane.questions {
                editor.delivery_enabled = writable;
            }
            self.thread_stream_disconnected = false;
            self.pending_cloud_thread = None;
            // Cold Cloud rows install their editor before the session is available.
            self.bottom_pane.set_task_mentions_enabled(/*enabled*/ true);
            self.set_composer_restricted_input_mode(/*mode*/ None);
            if !self.has_cloud_task_submission() {
                self.set_footer_hint_override(/*items*/ None);
            }
        }
    }

    pub(crate) fn archive_cloud_connection(&mut self) {
        self.thread_id = self.pending_cloud_thread.take();
        self.set_footer_hint_override(/*items*/ None);
    }

    pub(crate) fn cloud_input_turn(&self) -> Option<&str> {
        let turn = self.admitted_turn_id().or(self.last_turn_id());
        turn.filter(|_| self.thread_params_mode == crate::ThreadParamsMode::Cloud)
    }

    pub(crate) fn cloud_connection_pending(&self) -> bool {
        self.pending_cloud_thread.is_some()
    }

    pub(super) fn block_recovered_recall(&mut self) -> bool {
        let cloud_recovery = self.thread_params_mode == crate::ThreadParamsMode::Cloud
            && (self.read_only_history
                || self.input_queue.recovered_answers
                || self.input_queue.has_unconfirmed_messages());
        if !self.composer_is_empty()
            && (self.input_queue.recovered_queue
                || cloud_recovery
                || self
                    .input_queue
                    .queued_user_messages
                    .iter()
                    .any(|message| message.protect_draft_on_recall))
        {
            self.add_warning_message(
                "Save or clear your draft before editing a recovered message.".to_string(),
            );
            return true;
        }
        false
    }

    pub(super) fn protects_cloud_draft(&self) -> bool {
        let handoff = self.thread_params_mode == crate::ThreadParamsMode::Cloud
            && self.input_queue.resume_handoff.strong_count() > 0;
        (self.cloud_connection_pending() || handoff) && !self.composer_is_empty()
    }

    pub(crate) fn fail_cloud_connection(&mut self) {
        let reason = "Cloud conversation did not open";
        self.set_footer_hint_override(Some(vec![(reason.into(), "draft kept".into())]));
    }

    pub(crate) fn record_realtime_disconnect_failure(&mut self) {
        if self.realtime_conversation.end == super::realtime::RealtimeEnd::Backend
            || self.accept_pending_system_sleep()
        {
            return;
        }
        if matches!(
            self.realtime_conversation.phase,
            RealtimeConversationPhase::Starting | RealtimeConversationPhase::Active
        ) || self.realtime_retry_cleanup_pending()
        {
            self.record_realtime_failure(RealtimeFailureCause::AppServerDisconnect);
        }
    }

    pub(crate) fn pause_for_disconnect(&mut self) {
        self.pause_for_disconnect_inner(/*preserve_startup_input*/ false);
    }

    pub(crate) fn pause_for_rejected_startup(&mut self) {
        self.pause_for_disconnect_inner(/*preserve_startup_input*/ true);
    }

    fn pause_for_disconnect_inner(&mut self, preserve_startup_input: bool) {
        // Local pickers can survive disconnect, but queued server prompts cannot.
        self.bottom_pane.clear_delayed_prompts();
        self.permission_discovery = None;
        self.invalidate_permission_discovery();
        if !preserve_startup_input {
            self.cancel_startup_submission();
        }
        self.cancel_image_submission();
        // The app-server transport can fail while the separate WebRTC helper
        // still sends microphone audio. Retire local media before showing offline UI.
        self.record_realtime_disconnect_failure();
        let _ = self.reset_realtime_conversation();
        if let Some(questions) = &mut self.bottom_pane.questions {
            questions.delivery_enabled = false;
        }
        self.input_queue.suppress_queue_autosend = true;
        if !preserve_startup_input {
            self.set_initial_user_message_submit_suppressed(/*suppressed*/ true);
            if let Some(message) = self.initial_user_message.take() {
                self.restore_user_message_to_composer(message);
            }
        }
        // Startup notifications from the disconnected transport can no longer
        // finish. Only real turn activity should keep local commands busy.
        if self.mcp_startup_status.take().is_some() {
            self.update_task_running_state();
        }
        self.show_reconnecting();
        self.statusline_disconnected = true;
        self.refresh_status_line();
    }

    pub(crate) fn accepts_reconnect_shortcut(&self) -> bool {
        self.bottom_pane.accepts_reconnect_shortcut()
    }

    pub(crate) fn show_reconnecting(&mut self) {
        self.bottom_pane
            .set_status_timer_origin(Some(Instant::now()));
        self.bottom_pane.ensure_status_indicator();
        self.bottom_pane
            .set_interrupt_hint_visible(/*visible*/ false);
        self.set_status_header("Reconnecting to server…".to_string());
        self.set_disconnected_footer(/*can_retry*/ false);
    }

    fn set_disconnected_footer(&mut self, can_retry: bool) {
        let mut hints = Vec::new();
        if can_retry {
            hints.push((
                crate::key_hint::ctrl(KeyCode::Char('r')).display_label(),
                if self.composer_is_vim_enabled() {
                    "reconnect in Insert mode"
                } else {
                    "reconnect"
                }
                .into(),
            ));
        }
        hints.push((
            crate::key_hint::ctrl(KeyCode::Char('c')).display_label(),
            "quit".into(),
        ));
        self.set_footer_hint_override(Some(hints));
    }

    /// Restore local input only after replay, which can otherwise move interrupted queues into the draft.
    pub(crate) fn restore_reconnected_input(
        &mut self,
        input: Option<ThreadInputState>,
        confirmed_message_ids: &[String],
    ) {
        let running = self.turn_lifecycle.agent_turn_running;
        let reconnect_pending = input.as_ref().is_some_and(|input| input.reconnect_pending);
        if let Some(mut input) = input {
            if self.cloud_connection_pending() && self.last_turn_id().is_none() {
                self.turn_lifecycle.last_turn_id = input.input_turn_id.take();
            }
            // Navigation can continue an unresolved recovery while new steers are in flight.
            input.reconnect_pending |= input.has_unconfirmed_messages();
            // Pending compact/review requests have no message receipt to reconcile.
            input.recovered_queue |=
                input.user_turn_pending_start && input.safety_buffering_prompt.is_none();
            // Only an exact submission ID confirms receipt; missing or legacy history
            // must never cause us to retry an already submitted message automatically.
            if input.user_turn_pending_start
                && let Some(prompt) = input.safety_buffering_prompt.take()
            {
                input.queued_user_messages.push_front(QueuedUserMessage {
                    source: input.safety_buffering_source,
                    delivery: if input.reconnect_pending {
                        MessageDelivery::Unconfirmed(input.pending_user_message_client_id.take())
                    } else {
                        MessageDelivery::Unsent
                    },
                    ..QueuedUserMessage::from(prompt)
                });
                input
                    .queued_user_message_history_records
                    .push_front(UserMessageHistoryRecord::UserMessageText);
                input.recovered_queue |= !input.reconnect_pending;
            }
            self.update_input_collaboration_mode(&mut input, /*has_resumed_mode*/ false);
            self.restore_thread_input_state(
                Some(input),
                ThreadInputStateRestoreMode {
                    preserve_in_flight_turn: false,
                },
            );
        }
        if reconnect_pending || self.input_queue.has_unconfirmed_messages() {
            self.reconcile_recovered_messages(confirmed_message_ids);
        }
        if self.cloud_connection_pending() {
            self.set_composer_restricted_input_mode(/*mode*/ None);
        }
        self.warn_unconfirmed_input(reconnect_pending);
        self.turn_lifecycle.restore_running(running, Instant::now());
        self.update_task_running_state();
    }

    pub(crate) fn warn_unconfirmed_input(&mut self, reconnect_pending: bool) {
        if reconnect_pending
            && !self.cloud_connection_pending()
            && let Some(message) = self
                .input_queue
                .queued_user_messages
                .iter()
                .find(|message| {
                    matches!(
                        message.delivery,
                        MessageDelivery::Unconfirmed(_) | MessageDelivery::HeldSteer { .. }
                    )
                })
        {
            let preview = user_message_preview_text(message, /*history_record*/ None);
            let preview = if preview.trim().is_empty() {
                "message with attachments".into()
            } else {
                crate::text_formatting::truncate_text(&preview, /*max_graphemes*/ 80)
            };
            let notice =
                format!("Couldn't confirm whether “{preview}” was sent. It hasn't been resent.");
            self.add_info_message(notice, /*hint*/ None);
        }
    }

    /// Only submissions in flight need conversion to confirmed or held input.
    pub(crate) fn reconcile_cloud_input(&mut self, confirmed: &[String]) {
        if (self.input_queue.user_turn_pending_start || !self.input_queue.pending_steers.is_empty())
            && let Some(mut input) = self.capture_thread_input_state()
        {
            input.reconcile_confirmed_messages(confirmed);
            input.reconnect_pending = true;
            self.restore_reconnected_input(Some(input), confirmed);
        } else {
            self.reconcile_recovered_messages(confirmed);
        }
    }

    pub(crate) fn reconcile_recovered_messages(&mut self, confirmed_message_ids: &[String]) {
        super::user_messages::remove_confirmed_queued_messages(
            &mut self.input_queue.queued_user_messages,
            &mut self.input_queue.queued_user_message_history_records,
            confirmed_message_ids,
        );
        self.refresh_pending_input_preview();
    }

    pub(crate) fn pause_unavailable_thread(&mut self) {
        self.read_only_history = true;
        // Displaced calls can still block native scrollback, including the disconnect error.
        for call in self.transcript.mcp_calls.values() {
            if let Some(group) = &call.group {
                group.freeze_snapshot();
            }
        }
        self.sync_context_window_visibility();
        self.refresh_status_line();
        if let Some(questions) = &mut self.bottom_pane.questions {
            questions.delivery_enabled = false;
        }
        self.turn_lifecycle
            .restore_running(/*running*/ false, Instant::now());
        // Cached activity must not keep recovery commands blocked on an unavailable thread.
        self.review.is_review_mode = false;
        self.mcp_startup_status = None;
        // The disconnected stream already blocks sending until a live attachment replaces it.
        // A manual recovery hold would outlive that attachment, even after all receipts arrive.
        self.input_queue.recovered_queue |= !self.thread_stream_disconnected
            || self.is_read_only_view()
            || self.has_queued_question_answer()
            || (self.input_queue.user_turn_pending_start && self.safety_buffering_prompt.is_none());
        if self.input_queue.user_turn_pending_start
            && let Some(prompt) = self.safety_buffering_prompt.take()
        {
            self.input_queue
                .queued_user_messages
                .push_front(QueuedUserMessage {
                    source: self.safety_buffering_source,
                    delivery: MessageDelivery::Unconfirmed(
                        self.input_queue.pending_user_message_client_id.clone(),
                    ),
                    ..QueuedUserMessage::from(prompt)
                });
            self.input_queue
                .queued_user_message_history_records
                .push_front(UserMessageHistoryRecord::UserMessageText);
        }
        self.input_queue.user_turn_pending_start = false;
        if self.thread_stream_disconnected {
            for message in &mut self.input_queue.queued_user_messages {
                message.protect_draft_on_recall = true;
            }
            for steer in &mut self.input_queue.pending_steers {
                steer.needs_confirmation = true;
            }
            self.flush_answer_stream_with_separator();
        }
        self.update_task_running_state();
        self.refresh_pending_input_preview();
    }

    pub(crate) fn handle_disconnected_view_key(
        &mut self,
        key: KeyEvent,
        activation_key: Option<crate::key_hint::KeyBinding>,
    ) {
        if key.kind == KeyEventKind::Repeat && self.active_view_is(Self::RECONNECT_DISCARD_VIEW_ID)
        {
            return;
        }
        if crate::key_hint::ctrl(KeyCode::Char('c')).is_press(key) {
            let _ = self.cancel_active_disconnected_view();
        } else if self.active_view_is(Self::RECONNECT_VIEW_ID)
            && crate::key_hint::ctrl(KeyCode::Char('r')).is_press(key)
            && self.bottom_pane.list_keymap().action_for(key).is_none()
        {
            self.bottom_pane.dismiss_view_by_id(Self::RECONNECT_VIEW_ID);
            self.app_event_tx.send(AppEvent::RetryReconnect);
        } else {
            self.bottom_pane
                .handle_key_event_with_activation_key(key, activation_key);
        }
    }

    pub(crate) fn active_view_accepts_input_when_disconnected(&self) -> bool {
        self.bottom_pane
            .active_view_accepts_input_when_disconnected()
    }

    pub(crate) fn cancel_active_disconnected_view(&mut self) -> bool {
        let had_view = self.active_view_accepts_input_when_disconnected();
        if had_view {
            self.revert_terminal_title_setup_preview();
            let _ = self.bottom_pane.on_ctrl_c();
        }
        had_view
    }

    pub(crate) fn active_view_is(&self, view_id: &'static str) -> bool {
        self.bottom_pane.active_view_id() == Some(view_id)
    }

    pub(crate) fn composer_paste_deadline(&self) -> Option<Instant> {
        self.bottom_pane.composer_paste_deadline()
    }

    pub(crate) fn cancel_cloud_handoff_input(&mut self) -> CancellationEvent {
        if self.cloud_submission_freezes_composer() {
            self.cancel_startup_submission();
            return CancellationEvent::Handled;
        }
        // Count buffered terminal input as part of the draft before deciding to quit.
        self.bottom_pane.flush_composer_paste_burst();
        let cancellation = self.bottom_pane.on_ctrl_c();
        if cancellation == CancellationEvent::Handled {
            self.refresh_startup_recovery();
        }
        cancellation
    }

    pub(crate) fn set_composer_restricted_input_mode(&mut self, mode: Option<RestrictedInputMode>) {
        let pending = self.cloud_connection_pending();
        if pending && let Some(editor) = &mut self.bottom_pane.questions {
            editor.delivery_enabled = false;
            if editor.expanded {
                editor.set_expanded(/*expanded*/ false);
            }
        }
        let handoff = RestrictedInputMode::DraftHandoff;
        let mode = pending.then_some(handoff).or(mode);
        self.bottom_pane.set_composer_restricted_input_mode(mode);
    }

    pub(crate) fn handle_restricted_key(
        &mut self,
        key: KeyEvent,
        mode: RestrictedInputMode,
    ) -> KeyEventAction {
        if self.is_read_only_view() {
            return KeyEventAction::None;
        }
        if mode.is_handoff() {
            if self.cloud_submission_pending() && self.handle_startup_submission_key(key) {
                return KeyEventAction::None;
            }
            // Buffered typing also belongs to the draft. Queue the usual quit only when
            // Ctrl+D has no draft or active input surface to edit.
            if Self::is_ctrl_d_press(key)
                && self.composer_is_empty()
                && self.bottom_pane.no_modal_or_popup_active()
                && self.on_ctrl_d()
            {
                return KeyEventAction::None;
            }
            let protected = self.startup_submission_has_protected_input()
                || self.blocks_direct_input
                || !self.bottom_pane.composer_input_enabled();
            let composer = &self.bottom_pane.keymap().composer;
            if protected && (composer.undo.is_pressed(key) || composer.redo.is_pressed(key)) {
                return KeyEventAction::None;
            }
            let context = ClipboardPasteContext::DraftHandoff;
            if !protected
                && !self.cloud_connection_pending()
                && let Some(action) = self.image_paste_key_action(key, context)
            {
                return action;
            }
            let task = self.cloud_connection_pending()
                && self.view_id().backend_id.is_some()
                && self.cloud_task_login.strong_count() > 0
                && self.bottom_pane.is_startup_submit_key(key);
            let allow_submit = !protected && (mode == RestrictedInputMode::CloudHandoff || task);
            if self.bottom_pane.handle_draft_handoff_key(key, allow_submit) {
                let draft = self.composer_draft_snapshot();
                if !task || !draft.text.trim_start().starts_with('/') {
                    self.confirm_cloud_draft(draft);
                }
            }
            self.refresh_startup_recovery();
            return KeyEventAction::None;
        }
        let had_startup_submission = self.input_queue.startup_submission.is_some();
        let startup_key_handled = had_startup_submission
            && !self.startup_submission_has_protected_input()
            && (key.code == KeyCode::Null || self.handle_startup_submission_key(key));
        // Cancelling a confirmed startup prompt clears its footer override.
        if mode == RestrictedInputMode::Disconnected && had_startup_submission {
            self.set_disconnected_footer(/*can_retry*/ false);
        }
        if startup_key_handled {
            return KeyEventAction::None;
        }
        if self.input_queue.startup_submission.is_some()
            && !self.startup_submission_has_protected_input()
        {
            // Cursor movement must preserve the confirmed draft's paste provenance.
            let result = self.bottom_pane.handle_key_event(key);
            self.handle_composer_input_result(result, /*had_modal_or_popup*/ false);
            return KeyEventAction::None;
        }
        if self.handle_question_key(key) {
            return KeyEventAction::None;
        }
        if key.kind == KeyEventKind::Press && self.chat_keymap.edit_queued_message.is_pressed(key) {
            if self.block_recovered_recall() {
                return KeyEventAction::None;
            }
            if let Some(composer) = self.pop_latest_queued_composer_state() {
                self.restore_composer_state(composer);
            } else if let Some(steer) = self.input_queue.pending_steers.pop_back() {
                self.restore_user_message_to_composer(user_message_for_restore(
                    steer.user_message,
                    &steer.history_record,
                ));
                self.input_queue.recovered_queue &= !self.input_queue.pending_steers.is_empty();
            }
            self.bottom_pane.handle_restricted_key(
                KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
                RestrictedInputMode::Disconnected,
            );
            self.refresh_pending_input_preview();
            self.request_redraw();
        } else {
            let result = self.bottom_pane.handle_restricted_key(key, mode);
            self.handle_composer_input_result(result, /*had_modal_or_popup*/ false);
        }
        KeyEventAction::None
    }

    pub(crate) fn reconnect_failed(&mut self, can_retry: bool) {
        self.bottom_pane
            .set_status_timer_origin(/*started_at*/ None);
        self.bottom_pane.hide_status_indicator();
        self.set_disconnected_footer(can_retry);
        if can_retry {
            self.show_selection_view(SelectionViewParams {
                view_id: Some(Self::RECONNECT_VIEW_ID),
                title: Some("Couldn't reconnect to the app server".into()),
                subtitle: Some(
                    "Check that the server is running. Copy unsent work before exiting.".into(),
                ),
                allow_input_when_disconnected: true,
                items: vec![
                    SelectionItem {
                        name: "Try again".into(),
                        actions: vec![Box::new(|tx| tx.send(AppEvent::RetryReconnect))],
                        dismiss_on_select: true,
                        ..Default::default()
                    },
                    SelectionItem {
                        name: "Exit".into(),
                        actions: vec![Box::new(|tx| tx.send(AppEvent::ExitFromReconnect))],
                        // Keep Ctrl+C in the picker until the confirmation replaces it.
                        dismiss_on_select: false,
                        require_explicit_confirmation: true,
                        ..Default::default()
                    },
                ],
                ..SelectionViewParams::picker()
            });
            return;
        }
        self.add_error_message(
            "Automatic reconnect could not restore this session. Your draft is still editable. Copy it before quitting with Ctrl+C, then reconnect with the same command.".into(),
        );
    }
}
