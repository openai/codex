//! Acquires host execution capacity without blocking the submission dispatcher.
//! Input stays on the turn context until admission succeeds, so abort owns cleanup.

use std::sync::Arc;

use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use tokio_util::sync::CancellationToken;

use crate::agent::host::AgentTurnAdmission;
use crate::agent::host::AgentTurnAdmissionRequest;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_recording::Recording;
use crate::session::turn_recording::run_hooks_and_record_input_entries;
use crate::state::TurnState;
use codex_protocol::protocol::TurnAbortReason;
use codex_thread_store::PersistContext;
use tokio::sync::Mutex;

pub(super) async fn admit(
    session: &Arc<Session>,
    context: &Arc<TurnContext>,
    provider: &dyn AgentTurnAdmission,
    cancellation: &CancellationToken,
) -> Result<Vec<TurnInput>> {
    let guard = provider
        .admit_turn(AgentTurnAdmissionRequest {
            thread_id: session.thread_id,
            turn_id: context.sub_id.clone(),
        })
        .or_cancel(cancellation)
        .await
        .map_err(|_| CodexErr::new(CodexErrorDetails::TurnAborted))??;

    // Acquiring this lock waits for turn registration to finish before attaching the permit.
    // A cancelled/replaced task must never install its permit into a newer task,
    // even if recovery reused the turn ID.
    let mut active = session.active_turn.lock().await;
    let turn = active
        .as_mut()
        .filter(|turn| turn.turn_id.as_deref() == Some(context.sub_id.as_str()))
        .ok_or_else(|| CodexErr::new(CodexErrorDetails::TurnAborted))?;
    let task = turn
        .task
        .as_mut()
        .filter(|task| Arc::ptr_eq(&task.turn_context, context))
        .filter(|_| !cancellation.is_cancelled())
        .ok_or_else(|| CodexErr::new(CodexErrorDetails::TurnAborted))?;
    let input = context.take_initial_input().ok_or_else(|| {
        CodexErr::Fatal("initial input missing from the task awaiting host admission".into())
    })?;
    task._agent_execution_guard = Some(guard);
    turn.admitted = true;
    Ok(input)
}

impl Session {
    pub(crate) fn host_turn_admission(&self) -> Option<&dyn AgentTurnAdmission> {
        match &self.agent_runtime {
            crate::agent::host::AgentRuntimeServices::Controller => None,
            crate::agent::host::AgentRuntimeServices::Host(services) => {
                Some(services.turn_admission.as_ref())
            }
        }
    }

    /// Interruption and suspension stop the task before it can persist its initial input.
    pub(crate) async fn record_pending_initial_input(
        self: &Arc<Self>,
        context: &Arc<TurnContext>,
        turn_state: &Mutex<TurnState>,
        abort_reason: Option<&TurnAbortReason>,
    ) -> Result<()> {
        let Some(input) = context.take_initial_input() else {
            return Ok(());
        };
        let pending_input = self
            .input_queue
            .take_pending_input_for_turn_state(turn_state)
            .await;
        run_hooks_and_record_input_entries(
            self,
            context,
            &context.capture_current_model_info(),
            Some(&input),
            &pending_input,
            if abort_reason == Some(&TurnAbortReason::Interrupted) {
                Recording::Interrupted
            } else {
                Recording::Live(PersistContext::Standard)
            },
        )
        .await?;
        Ok(())
    }
}
