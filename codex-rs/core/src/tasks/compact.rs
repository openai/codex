use std::sync::Arc;

use super::emit_compact_metric;
use crate::compact_token_budget::run_manual_compact_task;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_features::Feature;
use codex_model_provider::RemoteCompactionSupport;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;

impl Session {
    pub(crate) async fn run_manual_compaction(
        self: Arc<Self>,
        ctx: Arc<TurnContext>,
        cancellation_token: CancellationToken,
    ) -> CodexResult<()> {
        let _profile_guard = ctx.turn_timing_state.begin_compaction();
        let _compaction_span = tracing::trace_span!(
            "codex.compaction",
            codex.turn.phase = "compaction",
            conversation.id = %self.thread_id,
            turn.id = %ctx.sub_id,
        );
        // Preparation errors must reach turn completion, which reports them to the client.
        self.check_rollout_budget()?;
        let step_context = self
            .capture_step_context(Arc::clone(&ctx), &cancellation_token)
            .await?;
        let world_state = Arc::new(
            self.build_world_state_for_step(&step_context, /*new_window*/ true)
                .await?,
        );
        if ctx.config.features.enabled(Feature::TokenBudget) {
            // Preparing the context may wait; this reset never sends a model request.
            self.check_rollout_budget()?;
            return run_manual_compact_task(self, step_context, world_state).await;
        }

        let result = match ctx.provider.capabilities().remote_compaction {
            RemoteCompactionSupport::V2 => {
                emit_compact_metric(
                    &self.services.session_telemetry,
                    "remote_v2",
                    /*manual*/ true,
                );
                crate::compact_remote_v2::run_remote_compact_task(
                    self.clone(),
                    step_context,
                    world_state,
                )
                .await
            }
            RemoteCompactionSupport::Unsupported => {
                emit_compact_metric(
                    &self.services.session_telemetry,
                    "local",
                    /*manual*/ true,
                );
                crate::compact::run_compact_task(self.clone(), step_context, world_state).await
            }
        };
        if let Err(err) = result {
            if super::ends_turn_as_interrupted(&err) {
                return Err(err);
            }
            let error = err.to_codex_protocol_error();
            if error.is_usage_limit() {
                // Compaction already emitted the error; notify extensions without emitting it twice.
                self.emit_turn_error_lifecycle(ctx.as_ref(), error, err.details())
                    .await;
            }
        }
        Ok(())
    }
}
