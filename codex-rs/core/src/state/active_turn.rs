//! A reservation acquires a turn ID during registration. The running turn
//! owns its input and execution permit. The finishing phase keeps the last
//! admission state visible to observers.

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
    Running(Box<RunningTurn>),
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
    /// Only one caller can take the running turn.
    fn into_running(self) -> Option<Box<RunningTurn>> {
        let Self::Running(running) = self else {
            return None;
        };
        Some(running)
    }
}

/// The caller that finishes the turn takes its remaining input.
pub(crate) struct FinishingTurn {
    pub(crate) running: Box<RunningTurn>,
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
            Phase::Running(running) => {
                let turn_id = running.turn_context.sub_id.clone();
                if matches!(running.admission, TurnAdmission::Granted { .. }) {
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

    pub(crate) fn running(&self) -> Option<&RunningTurn> {
        match &self.phase {
            Phase::Running(running) => Some(running),
            Phase::Preparing { .. } | Phase::Finishing { .. } => None,
        }
    }

    pub(crate) fn running_mut(&mut self) -> Option<&mut RunningTurn> {
        match &mut self.phase {
            Phase::Running(running) => Some(running),
            Phase::Preparing { .. } | Phase::Finishing { .. } => None,
        }
    }

    /// Injections can join a reservation before the worker starts.
    pub(crate) fn input_mut(&mut self) -> Option<&mut TurnInputQueue> {
        match &mut self.phase {
            Phase::Preparing { pending_input, .. } => Some(pending_input),
            Phase::Running(running) => Some(&mut running.pending_input),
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

    pub(crate) fn install(&mut self, build: impl FnOnce(TurnInputQueue) -> RunningTurn) {
        let Phase::Preparing {
            turn_id,
            pending_input,
        } = &mut self.phase
        else {
            unreachable!("bound the reservation before installing its task")
        };
        let running = build(std::mem::take(pending_input));
        debug_assert_eq!(turn_id.as_ref(), Some(&running.turn_context.sub_id));
        self.phase = Phase::Running(Box::new(running));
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
    pub(crate) fn finish(&mut self) -> Option<FinishingTurn> {
        self.running()?;
        let recorded = CancellationToken::new();
        let closing = Phase::Finishing {
            admission: self.admission(),
            recorded: recorded.clone(),
        };
        let running = std::mem::replace(&mut self.phase, closing).into_running()?;
        Some(FinishingTurn {
            running,
            state: Arc::clone(&self.turn_state),
            prompts: self.prompts.clone(),
            recorded: Some(recorded.drop_guard()),
            waiters: None,
        })
    }

    /// Conditional Stop keeps the slot. Existing waiters belong to the interruption.
    pub(crate) fn take_for_conditional_stop(&mut self) -> Option<FinishingTurn> {
        let mut closing = self.finish()?;
        closing.waiters = self.sampling_interrupt.take();
        Some(closing)
    }

    /// A detached slot has no new history writers to notify.
    pub(crate) fn detach(self) -> Option<FinishingTurn> {
        Some(FinishingTurn {
            running: self.phase.into_running()?,
            state: self.turn_state,
            prompts: self.prompts,
            recorded: None,
            waiters: self.sampling_interrupt,
        })
    }

    pub(crate) fn running_for_mut(&mut self, context: &TurnContext) -> Option<&mut RunningTurn> {
        self.running_mut()
            .filter(|running| running.turn_context.same_execution(context))
    }

    pub(crate) fn running_for(&self, expected: &TurnContext) -> Option<&RunningTurn> {
        self.running()
            .filter(|running| running.turn_context.same_execution(expected))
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
pub(crate) enum TurnKind {
    Regular,
    Review,
    Compact,
}

pub(crate) enum TurnAdmission {
    Pending,
    Granted { _guard: Option<AgentExecutionGuard> },
}

pub(crate) struct RunningTurn {
    pub(crate) pending_input: TurnInputQueue,
    pub(crate) span_link: Option<codex_otel::SpanLink>,
    pub(crate) kind: TurnKind,
    pub(crate) cancellation_token: CancellationToken,
    /// MCP reviews can span sampling attempts and must stop even while the sampler drains.
    pub(crate) mcp_elicitation_cancellation: CancellationToken,
    pub(crate) handle: AbortOnDropHandle<()>,
    pub(crate) turn_context: Arc<TurnContext>,
    pub(crate) admission: TurnAdmission,
    // Drops after the execution permit on abort. The finalizer holds it until the turn clears.
    pub(crate) slot_released: Option<tokio_util::sync::DropGuard>,
    /// Follows the turn into whichever finalizer claims its terminal event.
    pub(crate) outcome_handoff: Option<TaskTrackerToken>,
    pub(crate) _diagnostics_guard: GaugeGuard,
    // Recorded when the running turn drops.
    pub(crate) _timer: Option<codex_otel::Timer>,
}

#[cfg(test)]
#[path = "active_turn_fixture_tests.rs"]
pub(crate) mod fixtures;
