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
use crate::state::TurnAdmission;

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
    // A cancelled or replaced turn must never install its permit into a newer turn,
    // even if recovery reused the turn ID.
    let mut active = session.active_turn.lock().await;
    let running = active
        .as_mut()
        .and_then(crate::state::ActiveTurn::running_mut)
        .filter(|running| Arc::ptr_eq(&running.turn_context, context))
        .filter(|_| !cancellation.is_cancelled())
        .ok_or_else(|| CodexErr::new(CodexErrorDetails::TurnAborted))?;
    let input = context.take_initial_input().ok_or_else(|| {
        CodexErr::Fatal("initial input missing from the task awaiting host admission".into())
    })?;
    running.admission = TurnAdmission::Granted {
        _guard: Some(guard),
    };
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
}
