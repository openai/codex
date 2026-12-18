//! Completed turns retain the questions from each request the user started answering.
//! Message IDs survive removal so replay cannot reopen an answered or skipped question.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PageAction {
    Next,
    Send,
    Queue,
}

impl PendingQuestion {
    fn has_answer(&self) -> bool {
        matches!(self.answer, DraftAnswer::Freeform | DraftAnswer::Choice(_))
    }
}

impl AsyncQuestions {
    pub(crate) fn append(&mut self, message_id: &str, questions: &[AsyncUserInputQuestion]) {
        if questions.is_empty() || !self.state.seen_ids.insert(message_id.to_string()) {
            return;
        }
        let was_empty = self.state.pending.is_empty();
        let expires_at = (!self.expanded).then(|| Instant::now() + Duration::from_secs(30));
        for (index, question) in questions.iter().enumerate() {
            // Match the desktop's JSON.stringify([tool name, item id, question index]).
            let question_id =
                serde_json::json!(["request_user_input_async", message_id, index]).to_string();
            if self.state.answered_ids.contains(&question_id)
                || self.state.answered_ids.contains(message_id)
            {
                continue;
            }
            // Bound work before cloning or wrapping model-authored suggestions.
            let question = AsyncUserInputQuestion {
                title: question.title.clone(),
                options: question.options.as_ref().map(|options| {
                    options
                        .iter()
                        .take(32)
                        .filter(|label| label.len() <= 512)
                        .cloned()
                        .collect()
                }),
            };
            let has_options = question
                .options
                .as_ref()
                .is_some_and(|options| !options.is_empty());
            let mut options_state = ScrollState::new();
            options_state.selected_idx = has_options.then_some(0);
            self.state.pending.push(PendingQuestion {
                message_id: message_id.into(),
                question_id,
                question,
                options_state,
                answer: DraftAnswer::Empty,
                queue_answer: false,
                draft: ComposerDraft::default(),
                expires_at,
            });
        }
        if was_empty {
            self.state.async_turn_id = None;
            self.state.current_idx = 0;
            self.restore_current_draft();
        }
    }

    pub(crate) fn set_expanded(&mut self, expanded: bool) {
        self.save_current_draft();
        if !expanded {
            self.option_viewport.take();
        }
        self.expanded = expanded && !self.state.pending.is_empty();
        if self.expanded {
            self.snooze_auto_resolution();
        }
    }

    pub(crate) fn navigate(&mut self, forward: bool) -> bool {
        let next = if forward {
            self.state.current_idx.checked_add(1)
        } else {
            self.state.current_idx.checked_sub(1)
        };
        let Some(next) = next.filter(|&index| index < self.state.pending.len()) else {
            return false;
        };
        self.save_current_draft();
        self.state.current_idx = next;
        // A second press must not submit a draft from a page the user hasn't seen.
        self.needs_redraw.set(next + 1 == self.state.pending.len());
        self.restore_current_draft();
        true
    }

    pub(super) fn snooze_auto_resolution(&mut self) {
        for question in &mut self.state.pending {
            question.expires_at = None;
        }
    }

    pub(super) fn timer_remaining(&self, now: Instant) -> Option<Duration> {
        self.state
            .pending
            .iter()
            .filter_map(|question| question.expires_at?.checked_duration_since(now))
            .filter(|remaining| !remaining.is_zero())
            .min()
    }

    pub(crate) fn countdown(&self, now: Instant) -> Option<String> {
        self.timer_remaining(now)
            .filter(|remaining| *remaining <= Duration::from_secs(20))
            .map(|remaining| format!("{}s", remaining.as_secs_f64().ceil() as u64))
    }

    /// Result of skipping this page. None closes an empty batch.
    pub(super) fn skip_action(&self) -> Option<PageAction> {
        if self.state.current_idx + 1 < self.state.pending.len() {
            return Some(PageAction::Next);
        }
        let mut action = None;
        for page in self.state.pending.iter().take(self.state.current_idx) {
            if page.has_answer() {
                if page.queue_answer || self.queue_on_submit.get() {
                    return Some(PageAction::Queue);
                }
                action = Some(PageAction::Send);
            }
        }
        action
    }

    pub(crate) fn skip_would_submit(&self) -> bool {
        matches!(
            self.skip_action(),
            Some(PageAction::Send | PageAction::Queue)
        )
    }

    pub(super) fn go_next_or_submit(&mut self) {
        self.confirm_answer(/*queued*/ false);
    }

    pub(super) fn confirm_answer(&mut self, queued: bool) {
        if !self.delivery_enabled || self.needs_redraw.get() {
            return;
        }
        if self.focus_is_notes() {
            self.save_current_draft();
        } else if !self.save_visible_choice() {
            self.composer.show_footer_flash(
                "Scroll to read the entire option".into(),
                Duration::from_secs(5),
            );
            return;
        }
        let Some(page) = self.current_answer_mut().filter(|page| page.has_answer()) else {
            return;
        };
        page.queue_answer = queued;
        self.advance_or_submit();
    }

    pub(super) fn skip(&mut self) {
        if self.needs_redraw.get() || (!self.delivery_enabled && self.skip_would_submit()) {
            return;
        }
        self.composer.flush_pending_input();
        if let Some(page) = self.current_answer_mut() {
            page.answer = DraftAnswer::Empty;
            page.queue_answer = false;
            page.draft = ComposerDraft::default();
        }
        self.restore_current_draft();
        self.advance_or_submit();
    }

    fn advance_or_submit(&mut self) {
        if self.navigate(/*forward*/ true) {
            self.composer.reset_vim_mode();
            return;
        }
        let mut answers = Vec::new();
        // Retire exactly the pages in this batch on acceptance, including skips.
        let mut question_ids = Vec::new();
        let mut queued = self.queue_on_submit.get();
        for page in &self.state.pending {
            question_ids.push(page.question_id.clone());
            let text = match &page.answer {
                DraftAnswer::Freeform => page.draft.text_with_pending(),
                DraftAnswer::Choice(label) => label.clone(),
                DraftAnswer::Empty | DraftAnswer::UnreadChoice => continue,
            };
            queued |= page.queue_answer;
            answers.push(crate::async_question_reply::AsyncQuestionReply {
                answer: text.trim().to_owned(),
                question: page.question.title.clone(),
                question_item_id: page.question_id.clone(),
            });
        }
        if answers.is_empty() {
            self.remove_questions(&question_ids);
            return;
        }
        let reply = crate::async_question_reply::render(&answers);
        if reply.chars().count() > codex_protocol::user_input::MAX_USER_INPUT_TEXT_CHARS {
            self.composer.show_footer_flash(
                "Answer too long; shorten it before sending".into(),
                Duration::from_secs(5),
            );
        } else {
            self.submission = Some(QuestionSubmission {
                text: reply,
                question_ids,
                queued,
            });
        }
    }

    /// Filter a batch only when it leaves delivery for retry or restoration.
    /// The caller can drop the message when every answer has a receipt.
    pub(crate) fn prune_settled_answers(&self, text: &mut String) -> bool {
        let Some(mut answers) = crate::async_question_reply::parse(text) else {
            return false;
        };
        let count = answers.len();
        answers.retain(|answer| !self.is_answered(&answer.question_item_id));
        if !answers.is_empty() && answers.len() != count {
            *text = crate::async_question_reply::render(&answers);
        }
        answers.is_empty()
    }

    pub(crate) fn is_answered(&self, id: &str) -> bool {
        !id.is_empty()
            && (self.state.answered_ids.contains(id)
                || serde_json::from_str::<(String, String, usize)>(id).is_ok_and(
                    |(tool, source, _)| {
                        tool == "request_user_input_async"
                            && self.state.answered_ids.contains(&source)
                    },
                ))
    }

    /// Return whether resolving these answers changed the expanded question's input target.
    pub(crate) fn resolve_answers(&mut self, question_ids: &[String]) -> bool {
        // History can arrive before live questions or before restoring local drafts.
        self.state.answered_ids.extend(question_ids.iter().cloned());
        self.reconcile_pages(question_ids)
    }

    /// Expiring unrelated requests can change Next into Send just like a receipt.
    fn reconcile_pages(&mut self, question_ids: &[String]) -> bool {
        let before = self.skip_action();
        let changed = self.remove_questions(question_ids);
        let changed = self.retire_untouched_requests() || changed;
        if self.expanded && (changed || before != self.skip_action()) {
            self.needs_redraw.set(true);
        }
        changed
    }

    // Local acceptance removes pages without claiming a remote delivery receipt.
    pub(crate) fn remove_questions(&mut self, question_ids: &[String]) -> bool {
        // Older desktop replies identify the whole source message instead of one question.
        let answered = |question: &PendingQuestion| {
            question_ids.contains(&question.question_id)
                || question_ids.contains(&question.message_id)
        };
        if !self.state.pending.iter().any(answered) {
            return false;
        }
        let current_answered = self.current_answer().is_some_and(answered);
        let displayed_answer_changed = self.expanded && current_answered;
        if current_answered {
            self.composer.flush_pending_input();
        }
        let current_idx = self
            .state
            .pending
            .iter()
            .take(self.state.current_idx)
            .filter(|question| !answered(question))
            .count();
        self.state.pending.retain(|question| !answered(question));
        self.state.current_idx = if current_idx < self.state.pending.len() {
            current_idx
        } else {
            0
        };
        self.expanded &= !self.state.pending.is_empty();
        if current_answered {
            self.restore_current_draft();
            self.composer.reset_vim_mode();
        }
        displayed_answer_changed
    }

    /// Keep the user's editing position and all pages from each drafted request.
    /// Unrelated questions from the same turn must still expire.
    pub(crate) fn turn_completed(&mut self, turn_id: &str) -> bool {
        self.state.completed_turn = Some(turn_id.to_owned());
        self.snooze_auto_resolution();
        self.reconcile_pages(&[])
    }

    fn retire_untouched_requests(&mut self) -> bool {
        if self.state.completed_turn.is_none() {
            return false;
        }
        self.composer.cancel_history_search();
        self.save_current_draft();
        // Append and restore keep the pages of each request together.
        let expired = self
            .state
            .pending
            .chunk_by(|a, b| a.message_id == b.message_id)
            .filter(|pages| !pages.iter().any(PendingQuestion::has_answer))
            .flatten()
            .map(|page| page.question_id.clone())
            .collect::<Vec<_>>();
        let changed = self.remove_questions(&expired);
        if self.state.pending.is_empty() {
            self.state.completed_turn = None;
        }
        changed
    }

    pub(crate) fn turn_id(&self) -> Option<&str> {
        self.state
            .completed_turn
            .as_deref()
            .or(self.state.async_turn_id.as_deref())
    }

    pub(crate) fn expire_before_turn(&mut self, turn_id: &str) {
        if self.turn_id().is_some_and(|id| id != turn_id) {
            self.clear_pending();
        }
    }

    pub(crate) fn clear_pending(&mut self) {
        // Keep seen_ids so replay cannot restore questions from the previous prompt.
        self.state.clear_pending();
        self.expanded = false;
        self.submission = None;
        self.restore_current_draft();
        self.composer.reset_vim_mode();
    }

    pub(crate) fn capture(&mut self) -> QuestionState {
        self.composer.cancel_history_search();
        self.save_current_draft();
        self.state.expanded = self.expanded;
        self.state.clone()
    }

    pub(crate) fn restore(&mut self, saved: QuestionState) {
        let incoming = std::mem::replace(&mut self.state, saved);
        let mut answered_ids = incoming.answered_ids;
        answered_ids.extend(self.state.answered_ids.iter().cloned());
        self.state.pending.extend(
            incoming
                .pending
                .into_iter()
                .filter(|question| !self.state.seen_ids.contains(&question.message_id)),
        );
        self.state.seen_ids.extend(incoming.seen_ids);
        self.expanded = self.state.expanded && !self.state.pending.is_empty();
        if self.expanded {
            self.snooze_auto_resolution();
        }
        self.restore_current_draft();
        self.resolve_answers(&answered_ids.into_iter().collect::<Vec<_>>());
    }
}

impl QuestionState {
    /// Retire the pages but keep local skips and receipts when merging buffered items.
    pub(crate) fn clear_pending(&mut self) {
        self.completed_turn = None;
        self.async_turn_id = None;
        self.async_turn_started_at = None;
        self.pending.clear();
        self.current_idx = 0;
        self.expanded = false;
    }

    pub(crate) fn with_turn(mut self, turn: Option<&str>) -> Self {
        self.async_turn_id = self
            .completed_turn
            .as_deref()
            .or(self.async_turn_id.as_deref())
            .or(turn)
            .filter(|_| !self.pending.is_empty())
            .map(str::to_owned);
        self
    }
}
