//! User input submission, queue draining, and draft restore flow for `ChatWidget`.
//!
//! The queue data itself lives in `input_queue`; this module owns the app-level
//! effects around taking composer input, submitting user turns, draining queued
//! follow-ups, and restoring draft state across interrupts or thread switches.
//! Composer submissions resume transcript following before dispatch or startup queueing,
//! except for reversible settings pickers that preserve the reading position.

use super::*;
use crate::bottom_pane::prompt_args::parse_slash_name;
use crate::bottom_pane::slash_commands::SlashCommandItem;
use crate::bottom_pane::slash_commands::find_slash_command;

impl ChatWidget {
    pub(crate) fn set_parent_owned_thread(&mut self) {
        self.cancel_image_submission();
        self.blocks_direct_input = true;
        self.bottom_pane.set_parent_owned_thread();
    }

    pub(super) fn cloud_input_waiting(&self) -> bool {
        self.thread_stream_disconnected
            || (self.has_queued_follow_up_messages()
                && matches!(
                    self.pending_cloud_status,
                    Some(PendingCloudStatus::CheckingIdle(..))
                ))
    }

    pub(super) fn handle_composer_input_result(
        &mut self,
        input_result: InputResult,
        had_modal_or_popup: bool,
    ) {
        if let Some(room) = &self.dot_room {
            let (text, text_elements) = match input_result {
                InputResult::Submitted {
                    text,
                    text_elements,
                } => (text, text_elements),
                InputResult::Queued {
                    text,
                    text_elements,
                    pending_pastes,
                    ..
                } => crate::bottom_pane::ChatComposer::expand_pending_pastes(
                    &text,
                    text_elements,
                    &pending_pastes,
                ),
                InputResult::Command(
                    cmd @ (SlashCommand::Dot
                    | SlashCommand::Agents
                    | SlashCommand::Quit
                    | SlashCommand::Exit),
                ) => {
                    self.handle_slash_command_dispatch(cmd);
                    return;
                }
                InputResult::None => return,
                _ => {
                    self.add_info_message(
                        "Return to your coding thread to use this command.".into(),
                        /*hint*/ None,
                    );
                    return;
                }
            };
            let room = room.clone();
            let message = self.user_message_from_submission(text, text_elements);
            let problem = if !message.remote_image_urls.is_empty() {
                Some("Attach this image from a local file to send it to your Dot.")
            } else if message.local_images.len() > crate::dot::transport::MAX_IMAGES {
                Some("Send up to 10 images in one Dot message.")
            } else {
                None
            };
            if let Some(problem) = problem {
                self.restore_user_message_to_composer(message);
                self.add_info_message(problem.into(), /*hint*/ None);
            } else if !message.text.trim().is_empty() || !message.local_images.is_empty() {
                self.app_event_tx.send(AppEvent::FollowTranscript);
                let retry = self.dot_retry_draft.take().filter(|draft| {
                    message.local_images == draft.local_images
                        && draft.text == message.text
                        && draft.reply_id.as_ref()
                            == self.dot_reply.as_ref().map(|reply| &reply.message_id)
                });
                self.app_event_tx
                    .send(AppEvent::Dot(crate::dot::Event::Send {
                        room,
                        draft: Box::new(message),
                        reply_to: self.dot_reply.take(),
                        retry,
                    }));
            }
            return;
        }
        if matches!(
            input_result,
            InputResult::Command(_)
                | InputResult::ServiceTierCommand(_)
                | InputResult::CommandWithArgs(..)
        ) {
            self.dismiss_getting_started();
        }
        let settings_picker = matches!(
            &input_result,
            InputResult::Command(cmd) | InputResult::CommandWithArgs(cmd, ..)
                if matches!(cmd,
                    SlashCommand::Keymap | SlashCommand::Theme | SlashCommand::Config
                    | SlashCommand::Tui | SlashCommand::Experimental
                    | SlashCommand::Memories | SlashCommand::Pets
                )
        );
        let follow_transcript = match &input_result {
            // Opening settings is not a request to leave the current reading anchor.
            // Inline commands still follow so their output (including usage errors) is visible.
            InputResult::Command(SlashCommand::Goal) if self.persistent_mode_available() => false,
            InputResult::Command(
                SlashCommand::Model
                | SlashCommand::Persistent
                | SlashCommand::Presets
                | SlashCommand::Keymap
                | SlashCommand::Memories
                | SlashCommand::Config
                | SlashCommand::Title
                | SlashCommand::Status
                | SlashCommand::Statusline
                | SlashCommand::Theme,
            ) => false,
            InputResult::Command(_)
            | InputResult::ServiceTierCommand(_)
            | InputResult::CommandWithArgs(..) => true,
            InputResult::Submitted { .. }
            | InputResult::Queued { .. }
            | InputResult::ParentOwnedInputBlocked
            | InputResult::None => false,
        };
        if follow_transcript {
            self.app_event_tx.send(AppEvent::FollowTranscript);
        }
        match input_result {
            InputResult::Submitted {
                text,
                text_elements,
            } => {
                let user_message = self.user_message_from_submission(text, text_elements);
                if user_message.text.is_empty()
                    && user_message.local_images.is_empty()
                    && user_message.remote_image_urls.is_empty()
                {
                    return;
                }
                self.app_event_tx.send(AppEvent::FollowTranscript);
                let should_submit_now = !self.cloud_input_waiting()
                    && self.is_session_configured()
                    && (!self.is_plan_streaming_in_tui()
                        || self.turn_lifecycle.is_persistent_turn())
                    && (self.is_agent_turn_running() || !self.input_queue.wait_for_picker)
                    && !self.input_queue.submissions_paused()
                    && !self.input_queue.rate_limit_recovery_pending
                    && (!self.input_queue.user_turn_pending_start
                        || self.turn_lifecycle.agent_turn_running);
                if should_submit_now {
                    if self.only_user_shell_commands_running()
                        && !user_message.text.starts_with('!')
                    {
                        self.queue_user_message(user_message);
                        return;
                    }
                    // A persistent steer continues the current streamed reasoning item.
                    if !self.turn_lifecycle.is_persistent_turn() {
                        self.reasoning_buffer.clear();
                        self.reasoning_header = None;
                        self.reasoning_summary_parts.clear();
                        self.set_status_header(String::from("Working"));
                    }
                    self.submit_prompt(user_message, UserMessageSource::DirectEnter);
                } else {
                    self.queue_user_message(user_message);
                }
            }
            InputResult::Queued {
                text,
                text_elements,
                action,
                pending_pastes,
            } => {
                // Queue just the settings command. Images belong to the next draft.
                let user_message = if action == QueuedInputAction::PersistentCommand {
                    UserMessage::from(text)
                } else {
                    self.user_message_from_submission(text, text_elements)
                };
                if self.queue_user_message_with_options(user_message, action, pending_pastes) {
                    self.app_event_tx.send(AppEvent::FollowTranscript);
                }
            }
            InputResult::Command(cmd) => {
                self.handle_slash_command_dispatch(cmd);
                // A settings command can instead report why it is unavailable.
                if !follow_transcript && self.bottom_pane.no_modal_or_popup_active() {
                    self.app_event_tx.send(AppEvent::FollowTranscript);
                }
            }
            InputResult::ServiceTierCommand(command) => {
                self.handle_service_tier_command_dispatch(command);
            }
            InputResult::CommandWithArgs(cmd, args, text_elements) => {
                self.handle_slash_command_with_args_dispatch(cmd, args, text_elements);
            }
            InputResult::ParentOwnedInputBlocked => {
                self.add_error_message(PARENT_OWNED_INPUT_MESSAGE.to_string());
            }
            InputResult::None => {}
        }
        self.input_queue.wait_for_picker |=
            settings_picker && self.is_user_turn_pending_or_running();
        let closed_picker =
            self.input_queue.wait_for_picker && (settings_picker || had_modal_or_popup);
        if closed_picker && self.bottom_pane.no_modal_or_popup_active() {
            self.on_modal_or_popup_closed();
        } else if had_modal_or_popup && self.bottom_pane.no_modal_or_popup_active() {
            self.maybe_send_next_queued_input();
        }
    }

    pub(super) fn defer_input_until_settings_applied(&mut self) {
        if !self.bottom_pane.no_modal_or_popup_active() {
            self.input_queue.suppress_queue_autosend = true;
        }
    }

    pub(super) fn on_modal_or_popup_closed(&mut self) {
        if self.apply_pending_permission_profile() {
            return;
        }
        if self.cancel_pending_permission_profile_selection() {
            return;
        }
        if self.input_queue.suppress_queue_autosend {
            self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
        } else if self.input_queue.wait_for_picker && self.has_queued_follow_up_messages() {
            self.resume_queue_after_dispatch();
        } else {
            self.maybe_send_next_queued_input();
        }
    }

    /// Let the app switch chats or open another picker before taking the next input.
    pub(super) fn resume_queue_after_dispatch(&mut self) {
        let hold = self.pause_input_for_resume_handoff();
        self.app_event_tx.send(AppEvent::ResumeQueuedInput(hold));
    }

    pub(super) fn queue_user_message(&mut self, user_message: UserMessage) -> bool {
        self.queue_user_message_with_options_and_source(
            user_message,
            QueuedInputAction::Plain,
            Vec::new(),
            UserMessageSource::Prompt,
        )
    }

    pub(crate) fn set_queue_submissions_until_session_configured(&mut self, queue: bool) {
        self.bottom_pane
            .set_queue_submissions(queue && !self.is_session_configured());
    }

    pub(crate) fn queue_user_message_with_options(
        &mut self,
        user_message: UserMessage,
        action: QueuedInputAction,
        pending_pastes: Vec<(String, String)>,
    ) -> bool {
        self.queue_user_message_with_options_and_source(
            user_message,
            action,
            pending_pastes,
            UserMessageSource::Prompt,
        )
    }

    pub(super) fn queue_user_message_with_options_and_source(
        &mut self,
        user_message: UserMessage,
        action: QueuedInputAction,
        pending_pastes: Vec<(String, String)>,
        source: UserMessageSource,
    ) -> bool {
        if self.has_misalignment_policy_violation() {
            return false;
        }
        let should_run_now = !self.cloud_input_waiting()
            && self.is_session_configured()
            && !self.is_user_turn_pending_or_running()
            && !self.input_queue.wait_for_picker
            && !self.input_queue.submissions_paused()
            && !self.input_queue.rate_limit_recovery_pending;
        if !matches!(
            action,
            QueuedInputAction::ParseSlash | QueuedInputAction::PersistentCommand
        ) {
            self.dismiss_turn_welcome(/*replay_kind*/ None);
        }
        if !should_run_now || action != QueuedInputAction::Plain {
            let queued_slash_prompt = action == QueuedInputAction::ParseSlash
                && parse_slash_name(&user_message.text).is_none_or(|(name, args, _)| {
                    if name.contains('/') {
                        return true;
                    }
                    !args.trim().is_empty()
                        && find_slash_command(
                            name,
                            self.builtin_command_flags(),
                            &self.current_model_service_tier_commands(),
                        )
                        .is_some_and(|command| {
                            !command.supports_inline_args()
                                || matches!(
                                    command,
                                    SlashCommandItem::Builtin(
                                        SlashCommand::Plan | SlashCommand::Review
                                    )
                                )
                        })
                });
            let model_prompt = source == UserMessageSource::Prompt
                && (action == QueuedInputAction::Literal
                    || action == QueuedInputAction::Plain && !user_message.text.starts_with('!')
                    || queued_slash_prompt);
            // A restored turn's interrupt can arrive through history. Keep a live
            // follow-up tied to that turn, leaving outage input for the next one.
            let delivery = if !self.thread_stream_disconnected
                && !self.input_queue.submit_pending_steers_after_interrupt
                && source == UserMessageSource::Prompt
                && let Some(PendingCloudStatus::CheckingIdle(id, _)) = &self.pending_cloud_status
                && self.last_turn_id() == Some(id.as_str())
            {
                MessageDelivery::RestoreIfInterrupted(vec![id.as_str().into()])
            } else {
                MessageDelivery::Unsent
            };
            self.input_queue
                .queued_user_messages
                .push_back(QueuedUserMessage {
                    user_message,
                    prepared_images: None,
                    action,
                    delivery,
                    protect_draft_on_recall: false,
                    legacy_steer_turn: None,
                    pending_pastes,
                    source,
                });
            self.input_queue
                .queued_user_message_history_records
                .push_back(UserMessageHistoryRecord::UserMessageText);
            self.refresh_pending_input_preview();
            if model_prompt && !should_run_now {
                self.bottom_pane.clear_pending_questions();
            }
            if should_run_now {
                self.maybe_send_next_queued_input();
            }
            true
        } else {
            self.submit_user_message_with_history_and_shell_escape_policy(
                user_message,
                UserMessageHistoryRecord::UserMessageText,
                ShellEscapePolicy::Allow,
                source,
            )
            .0
        }
    }

    /// If idle and there are queued inputs, submit exactly one to start the next turn.
    pub(crate) fn maybe_send_next_queued_input(&mut self) -> bool {
        self.input_queue.wait_for_picker &=
            self.has_active_modal() || self.input_queue.resume_handoff.strong_count() > 0;
        if self.cloud_connection_pending() || !self.app_event_tx.view_focused() {
            return false;
        }
        if self.thread_stream_disconnected
            || self.pending_cloud_status.is_some()
            || !self.is_session_configured()
            || self.fork_in_progress
            || self.input_queue.wait_for_picker
            || self.has_misalignment_policy_violation()
            || self.input_queue.submissions_paused()
            || self.daybreak_refresh_pending
            || self.input_queue.rate_limit_recovery_pending
            || self.input_queue.recovered_queue
            || self.input_queue.recovered_answers
            || self.input_queue.has_unconfirmed_messages()
        {
            return false;
        }
        if self.blocks_direct_input {
            return false;
        }
        if self.is_user_turn_pending_or_running() {
            return false;
        }
        let mut submitted_follow_up = false;
        while !self.is_user_turn_pending_or_running() {
            let Some((mut queued_message, history_record)) = self.pop_next_queued_user_message()
            else {
                break;
            };
            if let MessageDelivery::AwaitingAttachment(op) = &queued_message.delivery {
                // The prompt already has a transcript cell and a recall entry.
                let AppCommand::UserTurn {
                    client_user_message_id,
                    ..
                } = op.as_ref()
                else {
                    unreachable!("only a startup user turn waits for an attachment");
                };
                if !self.submit_op((**op).clone()) {
                    self.input_queue
                        .queued_user_messages
                        .push_front(queued_message);
                    self.input_queue
                        .queued_user_message_history_records
                        .push_front(history_record);
                    return false;
                }
                self.input_queue.pending_user_message_client_id =
                    Some(client_user_message_id.clone());
                self.input_queue.pending_user_message_history_record = Some(history_record);
                self.input_queue.user_turn_pending_start = true;
                self.safety_buffering_source = queued_message.source;
                self.safety_buffering_prompt = Some(queued_message.into_user_message());
                submitted_follow_up = true;
                break;
            }
            queued_message.source = match queued_message.source {
                UserMessageSource::DirectEnter => UserMessageSource::Prompt,
                source => source,
            };
            match queued_message.action {
                QueuedInputAction::Plain => {
                    let source = queued_message.source;
                    submitted_follow_up = self
                        .submit_user_message_with_history_and_shell_escape_policy(
                            queued_message.into_user_message(),
                            history_record,
                            ShellEscapePolicy::Allow,
                            source,
                        )
                        .0;
                    break;
                }
                QueuedInputAction::Literal => {
                    let QueuedUserMessage {
                        user_message,
                        prepared_images,
                        pending_pastes,
                        source,
                        ..
                    } = queued_message;
                    let mut restored_pending_pastes = self.bottom_pane.composer_pending_pastes();
                    let mut used_paste_placeholders = restored_pending_pastes
                        .iter()
                        .map(|(placeholder, _)| placeholder.clone())
                        .collect();
                    let (mut user_message, pending_pastes) =
                        super::user_messages::remap_colliding_paste_placeholders(
                            user_message,
                            pending_pastes,
                            &mut used_paste_placeholders,
                        );
                    if !self.current_model().trim().is_empty()
                        && (self.current_model_supports_images()
                            || (user_message.local_images.is_empty()
                                && user_message.remote_image_urls.is_empty()))
                    {
                        (user_message.text, user_message.text_elements) =
                            crate::bottom_pane::ChatComposer::expand_pending_pastes(
                                &user_message.text,
                                user_message.text_elements,
                                &pending_pastes,
                            );
                    }
                    submitted_follow_up = self
                        .submit_user_message_with_prepared_images(
                            user_message,
                            history_record,
                            ShellEscapePolicy::Disallow,
                            source,
                            prepared_images,
                        )
                        .0;
                    if !submitted_follow_up {
                        restored_pending_pastes.extend(pending_pastes);
                        self.bottom_pane
                            .set_composer_pending_pastes(restored_pending_pastes);
                    }
                    break;
                }
                QueuedInputAction::ParseSlash | QueuedInputAction::PersistentCommand => {
                    self.dismiss_getting_started();
                    let drain = self.submit_queued_slash_prompt(queued_message);
                    if drain == QueueDrain::Stop {
                        submitted_follow_up = self.is_user_turn_pending_or_running();
                        break;
                    }
                }
                QueuedInputAction::RunShell => {
                    let drain = self.submit_queued_shell_prompt(queued_message.into_user_message());
                    if drain == QueueDrain::Stop {
                        submitted_follow_up = self.is_user_turn_pending_or_running();
                        break;
                    }
                }
            }
        }
        // Update the list to reflect the remaining queued messages (if any).
        self.refresh_pending_input_preview();
        submitted_follow_up
    }

    pub(crate) fn is_user_turn_pending_or_running(&self) -> bool {
        self.pending_image_submission.is_some()
            || self.input_queue.user_turn_pending_start
            || self.turn_lifecycle.is_running_or_admitted()
            || self.review.is_review_mode
            || (self.bottom_pane.is_task_running() && self.mcp_startup_status.is_none())
    }

    pub(super) fn only_user_shell_commands_running(&self) -> bool {
        self.turn_lifecycle.agent_turn_running
            && !self.running_commands.is_empty()
            && self
                .running_commands
                .values()
                .all(|command| command.source == ExecCommandSource::UserShell)
    }

    /// Rebuild and update the bottom-pane pending-input preview.
    pub(super) fn refresh_pending_input_preview(&mut self) {
        if self.input_queue.recovered_answers && !self.has_queued_question_answer() {
            self.input_queue.recovered_answers = false;
        }
        let has_queued = self.has_queued_follow_up_messages();
        self.input_queue.recovered_queue &=
            has_queued || !self.input_queue.pending_steers.is_empty();
        if let Some(questions) = &mut self.bottom_pane.questions {
            questions.has_queued_messages = has_queued;
        }
        let mut preview = self.input_queue.preview();
        if let Some(pending) = &self.pending_image_submission {
            preview.queued_messages.insert(
                /*index*/ 0,
                format!("Preparing images: {}", pending.message.text),
            );
        }
        self.bottom_pane.set_pending_input_preview(
            preview.queued_messages,
            preview.pending_steers,
            preview.rejected_steers,
        );
    }

    pub(crate) fn submit_user_message_with_mode(
        &mut self,
        text: String,
        mut collaboration_mode: CollaborationModeMask,
    ) {
        if self.blocks_direct_input {
            self.add_error_message(if let Some(reason) = self.read_only_thread {
                reason.message().to_string()
            } else {
                PARENT_OWNED_INPUT_MESSAGE.to_string()
            });
            return;
        }
        if collaboration_mode.mode == Some(ModeKind::Plan)
            && let Some(effort) = self.config.plan_mode_reasoning_effort.clone()
        {
            collaboration_mode.reasoning_effort = Some(Some(effort));
        }
        if self.turn_lifecycle.agent_turn_running
            && self.active_collaboration_mask.as_ref() != Some(&collaboration_mode)
        {
            self.add_error_message(
                "Cannot switch collaboration mode while a turn is running.".to_string(),
            );
            return;
        }
        self.set_collaboration_mask_from_user_action(collaboration_mode);
        let should_queue = self.is_plan_streaming_in_tui();
        let user_message = UserMessage {
            text,
            local_images: Vec::new(),
            remote_image_urls: Vec::new(),
            text_elements: Vec::new(),
            mention_bindings: Vec::new(),
        };
        if should_queue {
            self.queue_user_message(user_message);
        } else {
            self.submit_user_message(user_message);
        }
    }

    #[cfg(test)]
    pub(crate) fn queued_user_message_texts(&self) -> Vec<String> {
        self.input_queue
            .rejected_steers_queue
            .iter()
            .map(|message| message.text.clone())
            .chain(
                self.input_queue
                    .queued_user_messages
                    .iter()
                    .map(|message| message.text.clone()),
            )
            .collect()
    }
}
