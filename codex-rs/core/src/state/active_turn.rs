//! A reservation acquires a turn ID during registration. While the task
//! runs, it owns that ID and its execution permit. A finishing slot retains
//! the last admission state for observers.

use super::PendingApproval;
use super::TurnState;
use crate::agent::types::AgentExecutionGuard;
use crate::codex_thread::TurnAdmissionState;
use crate::session::SamplingInterrupt;
use crate::session::TurnInputQueue;
use crate::session::prompts::Prompts;
use crate::session::turn_context::TurnContext;
use codex_diagnostics::GaugeGuard;
use codex_protocol::ResponseItemId;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tokio_util::task::task_tracker::TaskTrackerToken;

#[derive(Default)]
pub(crate) struct ActiveTurn {
    phase: Phase,
    /// Waking on agent mail already recorded in history.
    pub(crate) from_recorded_mail: bool,
    pub(crate) sampling_interrupt: Option<SamplingInterrupt>,
    /// Hosted mail can leave the queue before its ID is visible in history.
    pub(crate) injected_mail_ids: HashSet<ResponseItemId>,
    pub(crate) prompts: Prompts,
    pub(crate) turn_state: Arc<Mutex<TurnState>>,
}

enum Phase {
    Preparing {
        turn_id: Option<String>,
        pending_input: TurnInputQueue,
    },
    Running(Box<RunningTask>),
    Finishing {
        admission: TurnAdmissionState,
        /// Waiters writing history can proceed after the final batch.
        recorded: CancellationToken,
    },
}

impl Default for Phase {
    fn default() -> Self {
        Self::Preparing {
            turn_id: None,
            pending_input: TurnInputQueue::default(),
        }
    }
}

impl Phase {
    /// Consuming the running phase gives exactly one caller the task.
    fn into_task(self) -> Option<Box<RunningTask>> {
        let Self::Running(task) = self else {
            return None;
        };
        Some(task)
    }
}

/// Taking a running task also gives the caller its remaining input.
pub(crate) struct FinishingTask {
    pub(crate) task: Box<RunningTask>,
    pub(crate) state: Arc<Mutex<TurnState>>,
    pub(crate) prompts: Prompts,
    /// A visible slot lets history writers proceed as soon as its last batch is recorded.
    pub(crate) recorded: Option<tokio_util::sync::DropGuard>,
    /// On cancellation the owner releases submissions waiting for the interruption.
    pub(crate) waiters: Option<SamplingInterrupt>,
}

impl ActiveTurn {
    pub(crate) fn admission(&self) -> TurnAdmissionState {
        match &self.phase {
            Phase::Preparing { turn_id, .. } => TurnAdmissionState::Pending {
                turn_id: turn_id.clone(),
            },
            Phase::Running(task) => {
                let turn_id = task.turn_context.sub_id.clone();
                if matches!(task.admission, TaskAdmission::Granted { .. }) {
                    TurnAdmissionState::Admitted { turn_id }
                } else {
                    TurnAdmissionState::Pending {
                        turn_id: Some(turn_id),
                    }
                }
            }
            Phase::Finishing { admission, .. } => admission.clone(),
        }
    }

    pub(crate) fn task(&self) -> Option<&RunningTask> {
        match &self.phase {
            Phase::Running(task) => Some(task),
            Phase::Preparing { .. } | Phase::Finishing { .. } => None,
        }
    }

    pub(crate) fn task_mut(&mut self) -> Option<&mut RunningTask> {
        match &mut self.phase {
            Phase::Running(task) => Some(task),
            Phase::Preparing { .. } | Phase::Finishing { .. } => None,
        }
    }

    /// Injections can join a reservation before the worker starts.
    pub(crate) fn input_mut(&mut self) -> Option<&mut TurnInputQueue> {
        match &mut self.phase {
            Phase::Preparing { pending_input, .. } => Some(pending_input),
            Phase::Running(task) => Some(&mut task.pending_input),
            Phase::Finishing { .. } => None,
        }
    }

    pub(crate) fn try_bind(&mut self, id: &str) -> bool {
        let Phase::Preparing {
            turn_id: turn_id @ None,
            ..
        } = &mut self.phase
        else {
            return false;
        };
        *turn_id = Some(id.to_owned());
        true
    }

    pub(crate) fn install(&mut self, build: impl FnOnce(TurnInputQueue) -> RunningTask) {
        let Phase::Preparing {
            turn_id,
            pending_input,
        } = &mut self.phase
        else {
            unreachable!("bound the reservation before installing its task")
        };
        let task = build(std::mem::take(pending_input));
        debug_assert_eq!(turn_id.as_ref(), Some(&task.turn_context.sub_id));
        self.phase = Phase::Running(Box::new(task));
    }

    pub(crate) fn input_barrier(&self) -> Option<CancellationToken> {
        match &self.phase {
            Phase::Finishing { recorded, .. } => Some(recorded.clone()),
            Phase::Preparing { .. } | Phase::Running(_) => None,
        }
    }

    pub(crate) fn is_finishing(&self) -> bool {
        matches!(self.phase, Phase::Finishing { .. })
    }

    /// Keep admission visible until the terminal event.
    pub(crate) fn finish(&mut self) -> Option<FinishingTask> {
        self.task()?;
        let recorded = CancellationToken::new();
        let closing = Phase::Finishing {
            admission: self.admission(),
            recorded: recorded.clone(),
        };
        let task = std::mem::replace(&mut self.phase, closing).into_task()?;
        Some(FinishingTask {
            task,
            state: Arc::clone(&self.turn_state),
            prompts: self.prompts.clone(),
            recorded: Some(recorded.drop_guard()),
            waiters: None,
        })
    }

    /// Conditional Stop keeps the slot. Existing waiters belong to the interruption.
    pub(crate) fn take_for_conditional_stop(&mut self) -> Option<FinishingTask> {
        let mut closing = self.finish()?;
        closing.waiters = self.sampling_interrupt.take();
        Some(closing)
    }

    /// A detached slot has no new history writers to notify.
    pub(crate) fn detach(self) -> Option<FinishingTask> {
        Some(FinishingTask {
            task: self.phase.into_task()?,
            state: self.turn_state,
            prompts: self.prompts,
            recorded: None,
            waiters: self.sampling_interrupt,
        })
    }

    pub(crate) fn task_for_mut(&mut self, context: &TurnContext) -> Option<&mut RunningTask> {
        self.task_mut()
            .filter(|task| task.turn_context.same_execution(context))
    }

    pub(crate) fn task_for(&self, expected: &TurnContext) -> Option<&RunningTask> {
        self.task()
            .filter(|task| task.turn_context.same_execution(expected))
    }

    pub(crate) async fn take_pending_approval(
        &self,
        approval_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Option<PendingApproval> {
        self.turn_state
            .lock()
            .await
            .remove_pending_approval(approval_id, expected_turn_id)
            .filter(|pending| !pending.sender.is_closed())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskKind {
    Regular,
    Review,
    Compact,
}

pub(crate) enum TaskAdmission {
    Pending,
    Granted { _guard: Option<AgentExecutionGuard> },
}

pub(crate) struct RunningTask {
    pub(crate) pending_input: TurnInputQueue,
    pub(crate) span_link: Option<codex_otel::SpanLink>,
    pub(crate) kind: TaskKind,
    pub(crate) cancellation_token: CancellationToken,
    /// MCP reviews can span sampling attempts and must stop even while the sampler drains.
    pub(crate) mcp_elicitation_cancellation: CancellationToken,
    pub(crate) handle: AbortOnDropHandle<()>,
    pub(crate) turn_context: Arc<TurnContext>,
    pub(crate) admission: TaskAdmission,
    // Drops after the execution permit on abort. The finalizer holds it until the turn clears.
    pub(crate) slot_released: Option<tokio_util::sync::DropGuard>,
    /// Follows the task into whichever finalizer claims its terminal event.
    pub(crate) outcome_handoff: Option<TaskTrackerToken>,
    pub(crate) _diagnostics_guard: GaugeGuard,
    // Timer recorded when the task drops to capture the full turn duration.
    pub(crate) _timer: Option<codex_otel::Timer>,
}

#[cfg(test)]
#[path = "active_turn_fixture_tests.rs"]
pub(crate) mod fixtures;
