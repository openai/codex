//! Agent-turn lifecycle state for `ChatWidget`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::time::Instant;

use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_utils_sleep_inhibitor::SleepInhibitor;

/// State of the interrupt-and-send hint in the last terminal frame.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SteerHint {
    Hidden,
    Pending,
    Acknowledged,
}

#[derive(Debug)]
pub(super) struct QuestionTurn {
    pub(super) id: String,
    pub(super) started_at: Option<i64>,
    pub(super) status: TurnStatus,
}

#[derive(Debug)]
pub(super) struct TurnLifecycleState {
    pub(super) sleep_inhibitor: SleepInhibitor,
    /// Tracks whether codex-core currently considers an agent turn to be in progress.
    pub(super) agent_turn_running: bool,
    /// Pin the running turn's behavior even if the next turn's settings change.
    pub(super) persistent_turn: bool,
    pub(super) sleep_item_id: Option<String>,
    pub(super) running_from_history: bool,
    pub(super) elapsed_at_idle: Option<(String, std::time::Duration)>,
    pub(super) last_turn_id: Option<String>,
    /// A delayed turn/completed can arrive after another turn has started.
    pub(super) completing_turn_id: Option<String>,
    /// The owner of the local question draft is independent of the activity indicator.
    pub(super) question_turn: Option<QuestionTurn>,
    pub(super) steer_hint: SteerHint,
    /// A live or restored turn makes the parent available for side-chat creation.
    pub(super) has_turn_history: bool,
    /// Cloud confirmed admission to a turn whose live start we have yet to process.
    pub(super) admitted_turn_id: Option<String>,
    pub(super) budget_limited_turn_ids: HashSet<String>,
    /// Terminal boundaries, including those waiting for their history page.
    pub(super) rendered_completion_turn_ids:
        HashMap<String, crate::history_cell::CompletionBoundary>,
    pub(super) generated_images: crate::history_cell::PendingGeneratedImages,
    pub(super) goal_status_active_turn_started_at: Option<Instant>,
}

impl TurnLifecycleState {
    pub(super) fn new(prevent_idle_sleep: bool) -> Self {
        Self {
            sleep_inhibitor: SleepInhibitor::new(prevent_idle_sleep),
            agent_turn_running: false,
            persistent_turn: false,
            sleep_item_id: None,
            running_from_history: false,
            elapsed_at_idle: None,
            last_turn_id: None,
            completing_turn_id: None,
            question_turn: None,
            steer_hint: SteerHint::Hidden,
            has_turn_history: false,
            admitted_turn_id: None,
            budget_limited_turn_ids: HashSet::new(),
            rendered_completion_turn_ids: HashMap::new(),
            generated_images: Default::default(),
            goal_status_active_turn_started_at: None,
        }
    }

    pub(super) fn start(&mut self, now: Instant) {
        self.steer_hint = SteerHint::Hidden;
        self.agent_turn_running = true;
        self.sleep_item_id = None;
        self.running_from_history = false;
        self.goal_status_active_turn_started_at = Some(now);
        self.sleep_inhibitor.set_turn_running(/*turn_running*/ true);
    }

    pub(super) fn finish(&mut self) {
        self.steer_hint = SteerHint::Hidden;
        self.agent_turn_running = false;
        self.persistent_turn = false;
        self.sleep_item_id = None;
        self.running_from_history = false;
        self.goal_status_active_turn_started_at = None;
        self.sleep_inhibitor
            .set_turn_running(/*turn_running*/ false);
    }

    pub(super) fn record_question_turn(&mut self, turn: &Turn) {
        self.question_turn = Some(QuestionTurn {
            id: turn.id.clone(),
            started_at: turn.started_at.or_else(|| {
                self.question_turn
                    .as_ref()
                    .filter(|previous| previous.id == turn.id)?
                    .started_at
            }),
            status: turn.status.clone(),
        });
    }

    /// A delayed completion can belong to an older turn outside the history page.
    /// Only a known later start supersedes another turn's draft, even after success.
    pub(super) fn record_question_completion(&mut self, turn: &Turn) {
        if let Some(owner) = &self.question_turn
            && owner.id != turn.id
            && !owner
                .started_at
                .zip(turn.started_at)
                .is_some_and(|(current, incoming)| incoming > current)
        {
            return;
        }
        self.record_question_turn(turn);
    }

    pub(super) fn fail_question_turn(&mut self, id: &str) {
        if let Some(turn) = &mut self.question_turn
            && turn.id == id
            && turn.status == TurnStatus::InProgress
        {
            turn.status = TurnStatus::Failed;
        }
    }

    pub(super) fn question_status(&self, id: &str) -> Option<&TurnStatus> {
        self.question_turn
            .as_ref()
            .filter(|turn| turn.id == id)
            .map(|turn| &turn.status)
    }

    pub(super) fn defer_completion(&mut self, turn: &Turn) {
        self.rendered_completion_turn_ids
            .entry(turn.id.clone())
            .or_insert(crate::history_cell::CompletionBoundary::Deferred);
    }

    pub(super) fn is_settled(&self, turn_id: &str) -> bool {
        self.rendered_completion_turn_ids.contains_key(turn_id)
    }

    pub(super) fn is_persistent_turn(&self) -> bool {
        self.agent_turn_running && self.persistent_turn
    }

    pub(super) fn is_running_or_admitted(&self) -> bool {
        self.agent_turn_running || self.admitted_turn_id.is_some()
    }

    pub(super) fn restore_running(&mut self, running: bool, now: Instant) {
        self.steer_hint = SteerHint::Hidden;
        self.agent_turn_running = running;
        self.goal_status_active_turn_started_at = running.then_some(now);
        self.sleep_inhibitor.set_turn_running(running);
    }

    pub(super) fn reset_thread(&mut self) {
        self.finish();
        self.last_turn_id = None;
        self.question_turn = None;
        self.elapsed_at_idle = None;
        self.has_turn_history = false;
        self.admitted_turn_id = None;
        self.budget_limited_turn_ids.clear();
        self.rendered_completion_turn_ids.clear();
        self.generated_images = Default::default();
    }

    pub(super) fn set_prevent_idle_sleep(&mut self, enabled: bool) {
        self.sleep_inhibitor = SleepInhibitor::new(enabled);
        self.sleep_inhibitor
            .set_turn_running(self.agent_turn_running);
    }

    pub(super) fn mark_budget_limited(&mut self, turn_id: String) {
        self.budget_limited_turn_ids.insert(turn_id);
    }

    pub(super) fn take_budget_limited(&mut self, turn_id: &str) -> bool {
        self.budget_limited_turn_ids.remove(turn_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_and_finish_update_running_state() {
        let mut state = TurnLifecycleState::new(/*prevent_idle_sleep*/ false);

        state.start(Instant::now());
        assert!(state.agent_turn_running);
        assert!(state.goal_status_active_turn_started_at.is_some());
        assert!(state.sleep_inhibitor.is_turn_running());

        state.finish();
        assert!(!state.agent_turn_running);
        assert!(state.goal_status_active_turn_started_at.is_none());
        assert!(!state.sleep_inhibitor.is_turn_running());
    }

    #[test]
    fn budget_limited_turn_ids_are_consumed() {
        let mut state = TurnLifecycleState::new(/*prevent_idle_sleep*/ false);

        state.mark_budget_limited("turn-1".to_string());

        assert!(state.take_budget_limited("turn-1"));
        assert!(!state.take_budget_limited("turn-1"));
    }
}
