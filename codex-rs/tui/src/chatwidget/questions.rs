//! Connect the retained question editor to ordinary input delivery and queue navigation.
//! Only an accepted local send or queue operation consumes an asynchronous answer.

use super::*;
use crate::bottom_pane::QuestionSubmission;
use crate::tui::MouseCapture;
use codex_protocol::items::AsyncUserInputQuestion;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveredAnswers {
    PruneSettled,
    ReviewUnresolved,
}

impl ChatWidget {
    pub(crate) fn mouse_capture(&self, owned_screen: bool) -> MouseCapture {
        if owned_screen
            && !self.bottom_pane.has_active_modal()
            && self
                .bottom_pane
                .questions
                .as_ref()
                .is_some_and(|q| q.expanded)
        {
            MouseCapture::Disabled
        } else {
            MouseCapture::Inherit
        }
    }

    pub(super) fn take_question_drafts(&mut self) -> Option<Vec<String>> {
        if matches!(
            self.pending_notification,
            Some(Notification::AsyncQuestion { .. })
        ) {
            self.pending_notification = None;
        }
        self.bottom_pane.take_question_drafts()
    }

    pub(crate) fn needs_question_answer_history(&self) -> bool {
        self.bottom_pane
            .questions
            .as_ref()
            .is_some_and(|questions| questions.unanswered_count() > 0)
            || self.has_queued_question_answer()
    }

    pub(super) fn has_queued_question_answer(&self) -> bool {
        self.input_queue
            .queued_user_messages
            .iter()
            .any(|message| message.source == UserMessageSource::QuestionAnswer)
            || self
                .input_queue
                .rejected_steer_sources
                .contains(&UserMessageSource::QuestionAnswer)
    }

    pub(crate) fn prepare_automatic_question_recovery(&mut self, turns: &[Turn]) {
        let ended = turns.iter().any(|turn| {
            Some(turn.id.as_str()) == self.last_turn_id() && turn.status != TurnStatus::InProgress
        });
        self.recover_questions(turns, ended);
    }

    pub(crate) fn recover_questions(&mut self, turns: &[Turn], ended: bool) {
        let confirmed: Vec<_> = turns
            .iter()
            .flat_map(Turn::item_payloads)
            .filter_map(|item| match item {
                ThreadItemPayload::UserMessage { content, .. } => {
                    crate::async_question_reply::parse_input(content)
                }
                _ => None,
            })
            .flatten()
            .map(|answer| answer.question_item_id)
            .collect();
        if ended && let Some(drafts) = self.take_question_drafts() {
            self.restore_question_drafts(&drafts);
        }
        self.bottom_pane
            .question_editor()
            .resolve_answers(&confirmed);
        self.prune_recovered_answers();
    }

    pub(super) fn restore_question_drafts(&mut self, drafts: &[String]) {
        if !drafts.is_empty() && self.protects_cloud_draft() {
            // Never append an old answer to the draft being edited during Cloud setup.
            let answer = drafts.join("\n\n").into();
            let message = QueuedUserMessage::new(answer, QueuedInputAction::Literal);
            let queue = &mut self.input_queue;
            queue.queued_user_messages.push_back(message);
            let history = UserMessageHistoryRecord::UserMessageText;
            queue.queued_user_message_history_records.push_back(history);
            queue.recovered_queue = true;
        } else {
            self.bottom_pane.append_question_drafts(drafts);
        }
    }

    pub(super) fn prune_recovered_answers(&mut self) {
        self.reconcile_recovered_answers(RecoveredAnswers::PruneSettled);
    }

    pub(crate) fn review_recovered_question_answers(&mut self) {
        if self.input_queue.recovered_answers {
            self.reconcile_recovered_answers(RecoveredAnswers::ReviewUnresolved);
        }
    }

    fn reconcile_recovered_answers(&mut self, disposition: RecoveredAnswers) {
        let questions = self.bottom_pane.question_editor();
        let settled = |message: &UserMessage| {
            crate::async_question_reply::parse(&message.text).is_some_and(|answers| {
                answers
                    .iter()
                    .all(|answer| questions.is_answered(&answer.question_item_id))
            })
        };
        let mut drafts = Vec::new();
        let review = disposition == RecoveredAnswers::ReviewUnresolved;
        let queue = &mut self.input_queue;
        for index in (0..queue.queued_user_messages.len()).rev() {
            let row = &queue.queued_user_messages[index];
            if row.source != UserMessageSource::QuestionAnswer
                || row.delivery != MessageDelivery::Unsent
            {
                continue;
            }
            let answered = settled(row);
            if (answered || review)
                && let Some(message) = queue.queued_user_messages.remove(index)
            {
                let history = queue.queued_user_message_history_records.remove(index);
                if !answered {
                    drafts.push(
                        user_message_for_restore(
                            message.into_user_message(),
                            &history.unwrap_or(UserMessageHistoryRecord::UserMessageText),
                        )
                        .text,
                    );
                }
            }
        }
        for index in (0..queue.rejected_steers_queue.len()).rev() {
            if queue.rejected_steer_sources.get(index) != Some(&UserMessageSource::QuestionAnswer) {
                continue;
            }
            let answered = settled(&queue.rejected_steers_queue[index]);
            if (answered || review)
                && let Some(message) = queue.rejected_steers_queue.remove(index)
            {
                let history = queue.rejected_steer_history_records.remove(index);
                queue.rejected_steer_sources.remove(index);
                if !answered {
                    drafts.push(
                        user_message_for_restore(
                            message,
                            &history.unwrap_or(UserMessageHistoryRecord::UserMessageText),
                        )
                        .text,
                    );
                }
            }
        }
        // Preserve queue order in the draft, with previously rejected steers first.
        drafts.reverse();
        self.restore_question_drafts(&drafts);
        self.input_queue.recovered_answers = self.has_queued_question_answer();
        self.refresh_pending_input_preview();
    }

    pub(super) fn add_async_questions(
        &mut self,
        message_id: &str,
        questions: &[AsyncUserInputQuestion],
    ) {
        let previous_count = self.bottom_pane.question_editor().unanswered_count();
        self.bottom_pane.push_async_questions(message_id, questions);
        let added_count = self.bottom_pane.question_editor().unanswered_count() - previous_count;
        if added_count > 0 {
            let title = match questions {
                [question] if !question.title.trim().is_empty() => {
                    truncate_text(question.title.trim(), /*max_graphemes*/ 30)
                }
                _ if added_count == 1 => "Question requested".to_string(),
                _ => format!("{added_count} questions requested"),
            };
            self.notify(Notification::AsyncQuestion { title });
        }
        self.refresh_pending_input_preview();
    }

    pub(super) fn handle_question_key(&mut self, key: KeyEvent) -> bool {
        if self.bottom_pane.has_active_view() {
            return false;
        }
        if key.kind == KeyEventKind::Release {
            return self
                .bottom_pane
                .questions
                .as_ref()
                .is_some_and(|q| q.expanded);
        }
        let expanded = self
            .bottom_pane
            .questions
            .as_ref()
            .is_some_and(|q| q.expanded);
        let editing = expanded
            && self
                .bottom_pane
                .questions
                .as_ref()
                .is_some_and(|q| q.handles_key_as_editing(key));
        let forward = self.chat_keymap.edit_queued_message.is_pressed(key);
        let backward = self.chat_keymap.prompt_stack_back.is_pressed(key);
        if key.kind == KeyEventKind::Press && !editing && (forward || backward) {
            if let Some(questions) = self.bottom_pane.questions.as_mut().filter(|q| q.expanded) {
                if questions.navigate(forward) {
                    self.request_redraw();
                    return true;
                }
                if backward {
                    questions.set_expanded(/*expanded*/ false);
                    self.request_redraw();
                    return true;
                }
            } else if forward
                && self.bottom_pane.no_modal_or_popup_active()
                && let Some(questions) = self
                    .bottom_pane
                    .questions
                    .as_mut()
                    .filter(|q| q.unanswered_count() > 0)
            {
                questions.set_expanded(/*expanded*/ true);
                self.request_redraw();
                return true;
            }
            if expanded
                && forward
                && !self.blocks_direct_input
                && !self.block_recovered_recall()
                && let Some(composer) = self.pop_latest_queued_composer_state()
            {
                if let Some(questions) = &mut self.bottom_pane.questions {
                    questions.set_expanded(/*expanded*/ false);
                }
                self.restore_composer_state(composer);
                self.refresh_pending_input_preview();
                self.request_redraw();
                return true;
            }
            return expanded;
        }
        if !expanded {
            return false;
        }
        if key.code == KeyCode::Esc && self.local_settings.tui.question_esc_back && !editing {
            if let Some(questions) = &mut self.bottom_pane.questions {
                questions.set_expanded(/*expanded*/ false);
            }
        } else if key_hint::ctrl(KeyCode::Char('c')).is_press(key) {
            self.on_ctrl_c();
        } else {
            let interrupting = !editing && self.chat_keymap.interrupt_turn.is_pressed(key);
            self.bottom_pane.handle_key_event(key);
            if interrupting {
                self.pause_active_goal_for_interrupt();
            }
            let submission = self
                .bottom_pane
                .questions
                .as_mut()
                .and_then(|q| q.submission.take());
            if let Some(submission) = submission {
                let (text, queued) = match submission {
                    QuestionSubmission::Submit(text) => (text, false),
                    QuestionSubmission::Queue(text) => (text, true),
                };
                if self.blocks_direct_input {
                    self.add_error_message(PARENT_OWNED_INPUT_MESSAGE.to_string());
                    return true;
                }
                if self.has_misalignment_policy_violation() {
                    return true;
                }
                let main = self.bottom_pane.composer_draft_snapshot();
                let accepted = if queued
                    || self.cloud_input_waiting()
                    || self.input_queue.submissions_paused()
                    || (self.is_plan_streaming_in_tui()
                        && !self.turn_lifecycle.is_persistent_turn())
                    || self.input_queue.user_turn_pending_start
                        && !self.turn_lifecycle.agent_turn_running
                    || self.only_user_shell_commands_running()
                {
                    self.queue_user_message_with_options_and_source(
                        UserMessage::from(text),
                        QueuedInputAction::Plain,
                        Vec::new(),
                        UserMessageSource::QuestionAnswer,
                    )
                } else {
                    self.submit_user_message_with_history_and_shell_escape_policy(
                        UserMessage::from(text),
                        UserMessageHistoryRecord::UserMessageText,
                        ShellEscapePolicy::Disallow,
                        UserMessageSource::QuestionAnswer,
                    )
                    .0
                };
                if accepted {
                    self.input_queue.recovered_answers |= self.thread_stream_disconnected;
                    if let Some(questions) = &mut self.bottom_pane.questions {
                        questions.accept_answer();
                    }
                } else if self.bottom_pane.composer_draft_snapshot() != main {
                    let cursor = main.cursor;
                    self.restore_composer_state(ThreadComposerState {
                        text: main.text,
                        command_prefix: main.command_prefix.unwrap_or_default(),
                        disconnected_command: None,
                        text_elements: main.text_elements,
                        local_images: main.local_images,
                        remote_image_urls: main.remote_image_urls,
                        mention_bindings: main.mention_bindings,
                        pending_pastes: main.pending_pastes,
                    });
                    self.bottom_pane.set_composer_cursor(cursor);
                }
            }
        }
        self.request_redraw();
        true
    }
}
