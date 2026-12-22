//! Admits an installed turn and keeps its execution permit through completion.

use super::admission;
use super::regular;
use crate::session::SamplingInterrupt;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use futures::future::BoxFuture;
use std::ops::ControlFlow;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::trace_span;
use tracing::warn;

pub(super) enum AttemptOutcome {
    /// A queued steer can still run even if a hook stopped the prompt before inference.
    Agent(Option<String>),
    Finished,
}

impl Session {
    async fn may_continue_sampling(&self, ctx: &TurnContext) -> bool {
        ctx.terminal_error.lock().await.is_none() && !self.work_budget().is_exhausted()
    }

    pub(super) async fn run_installed_turn(
        self: &Arc<Self>,
        ctx: Arc<TurnContext>,
        task_kind: TaskKind,
        input: Vec<TurnInput>,
        cancellation: CancellationToken,
        command: Option<BoxFuture<'static, CodexResult<Option<String>>>>,
    ) {
        let mut _tool_result_capture = None;
        let agent_turn = command.is_none();
        let mut on_admitted = || {
            if task_kind == TaskKind::Regular
                && self.services.executed_tool_calls.captures_result_bodies()
                && self.services.analytics_events_client.is_enabled()
            {
                _tool_result_capture = self.services.executed_tool_calls.begin_turn(&ctx);
            }
            ctx.turn_metadata_state.admit_git_enrichment();
            if agent_turn {
                regular::on_admitted(&ctx);
            }
        };
        let announce = async {
            // Reviews forward the start of their delegate.
            if task_kind != TaskKind::Review {
                self.emit_turn_started(&ctx, task_kind).await;
            }
        };
        // A hosted turn must be interruptible while it waits for capacity.
        // Native turns already have capacity when their start becomes visible.
        let admission = match self.host_turn_admission() {
            Some(provider) => {
                announce.await;
                let input = admission::admit(self, &ctx, provider, &cancellation).await;
                if input.is_ok() {
                    on_admitted();
                }
                input
            }
            None => {
                on_admitted();
                announce.await;
                Ok(input)
            }
        };

        let result = match (admission, command) {
            (Err(err), _) => Err(err),
            (Ok(_), Some(command)) => command
                .instrument(trace_span!("session_task.run"))
                .await
                .map(|_| AttemptOutcome::Finished),
            (Ok(input), None) => {
                let run: BoxFuture<'_, ()> = Box::pin(regular::run(self, ctx, input, cancellation));
                return run.await;
            }
        };
        let _ = self.finish_attempt(&ctx, result, &cancellation).await;
    }

    pub(super) async fn finish_attempt(
        self: &Arc<Self>,
        ctx: &Arc<TurnContext>,
        outcome: CodexResult<AttemptOutcome>,
        cancellation: &CancellationToken,
    ) -> ControlFlow<()> {
        let (result, agent_succeeded) = match outcome {
            Ok(AttemptOutcome::Agent(message)) => (Ok(message), true),
            Ok(AttemptOutcome::Finished) => (Ok(None), false),
            Err(err) => (Err(err), false),
        };
        // Queued input can skip the flush. For a steer arriving during the flush,
        // try_finish_turn checks again under the lock that closes the queue.
        if agent_succeeded
            && !cancellation.is_cancelled()
            && self.may_continue_sampling(ctx).await
            && !SamplingInterrupt::is_requested_for(self, ctx).await
            && matches!(self.has_input_for_sampling(ctx).await, Ok(true))
        {
            return ControlFlow::Continue(());
        }

        // Private reviewers save their transcript together with the terminal event.
        // Errors and cancellation retain their existing save path.
        if (!self.is_private_guardian_reviewer().await
            || cancellation.is_cancelled()
            || result.is_err())
            && let Err(err) = self.flush_rollout().await
        {
            warn!("failed to flush rollout before completing turn: {err}");
            let message = format!(
                "Failed to save the conversation transcript; \
                 Codex will continue retrying. Error: {err}"
            );
            self.send_event(ctx, EventMsg::Warning(WarningEvent { message }))
                .await;
        }
        if cancellation.is_cancelled() {
            return ControlFlow::Break(());
        }
        let can_continue = agent_succeeded && self.may_continue_sampling(ctx).await;
        self.try_finish_turn(Arc::clone(ctx), result, can_continue)
            .await
    }
}
