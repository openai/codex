//! Applies extension-requested interruption only if the selected turn is still active.
//! Conditional interruption preserves queued input and acknowledges before joining the task.

use super::session::Session;
use crate::codex_thread::CodexThread;
use crate::state::ActiveTurn;
use codex_extension_api::ThreadIdleCause;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::TurnAbortReason;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tracing::Instrument;

#[cfg(test)]
#[path = "extension_interruption_tests.rs"]
mod tests;

impl CodexThread {
    /// Interrupts the named active turn unless it has queued input.
    /// Emits `TurnAborted` without adding a synthetic `<turn_aborted>` message
    /// to the next model request.
    /// Returns the decision before joining cancellation, so tool callbacks can await it.
    /// Like [`Op::Interrupt`], this does not notify idle contributors; the caller owns wakeup.
    pub async fn interrupt_if_no_pending_input(&self, turn_id: &str) -> CodexResult<bool> {
        let cancellation_token = {
            let active = self.session.active_turn.lock().await;
            let Some(task) = active.as_ref().and_then(ActiveTurn::task) else {
                return Ok(false);
            };
            if task.turn_context.sub_id != turn_id {
                return Ok(false);
            }
            task.cancellation_token.clone()
        };
        let (reply, mut result) = oneshot::channel();
        tokio::select! {
            biased;
            result = async {
                self.submit(Op::InterruptIfNoPendingInput {
                    turn_id: turn_id.to_owned(),
                    reply,
                }).await?;
                (&mut result).await.map_err(|_| CodexErr::InternalAgentDied)
            } => result,
            // An earlier interrupt may already be waiting for this tool callback to finish.
            // Cancellation can also race with a decision sent by this request.
            _ = cancellation_token.cancelled() => match result.try_recv() {
                Ok(decision) => Ok(decision),
                Err(TryRecvError::Empty | TryRecvError::Closed) => Ok(false),
            },
        }
    }
}

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the turn identity and pending input check must be atomic with taking the task"
    )]
    pub(crate) async fn interrupt_turn_if_no_pending_input(
        self: &Arc<Self>,
        turn_id: &str,
        reply: oneshot::Sender<bool>,
    ) {
        let closing = {
            let mut active = self.active_turn.lock().await;
            let Some(turn) = active.as_mut().filter(|turn| {
                turn.task()
                    .is_some_and(|task| task.turn_context.sub_id == turn_id)
            }) else {
                let _ = reply.send(false);
                return;
            };
            if !turn.turn_state.lock().await.pending_input.is_empty()
                || self.input_queue.has_pending_mailbox_items().await
                || reply.is_closed()
            {
                let _ = reply.send(false);
                return;
            }
            self.mark_interrupted();
            // Keep the slot occupied so injected mail can wake only after TurnAborted.
            turn.take_for_conditional_stop()
        };
        // The caller may be inside the task that cancellation must join.
        let _ = reply.send(closing.is_some());
        if let Some(closing) = closing {
            self.finish_abort(
                closing,
                TurnAbortReason::Interrupted,
                crate::tasks::AbortScope::IfNoPendingInput,
                /*error*/ None,
                std::future::ready(()),
            )
            .await;
        }
    }

    pub(crate) async fn interrupt_turn_with_warning(
        self: &Arc<Self>,
        turn: Arc<super::turn_context::TurnContext>,
        warning: EventMsg,
        error: Option<ErrorEvent>,
    ) {
        if self
            .active_turn
            .lock()
            .await
            .as_ref()
            .and_then(|active| active.task_for(&turn))
            .is_none()
        {
            return;
        }
        self.send_event(turn.as_ref(), warning).await;
        let runtime = self.services.runtime_handle.clone();
        let session = Arc::clone(self);
        drop(
            runtime.spawn(
                async move {
                    if session
                        .abort_turn_if_active(&turn, TurnAbortReason::Interrupted, error)
                        .await
                    {
                        // Extension aborts bypass normal task completion; user interrupts do not.
                        session
                            .emit_thread_idle_lifecycle_if_idle(ThreadIdleCause::Interrupted)
                            .await;
                    }
                }
                .in_current_span(),
            ),
        );
    }
}
