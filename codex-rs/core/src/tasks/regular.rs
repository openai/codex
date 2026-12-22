//! Prepare the agent once and keep its MCP requirements across late steers.

use crate::agent::helper_daybreak::turn::SavedProgramResolution;
use std::sync::Arc;

use codex_async_utils::OrCancelExt;
use codex_extension_api::TurnStartPhase;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use tokio_util::sync::CancellationToken;

use super::worker::AttemptOutcome;
use crate::client::ModelClientSession;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::startup_prewarm::SessionStartupPrewarmResolution;
use crate::session::turn::McpStartupRequirements;
use crate::session::turn::run_turn;
use crate::session::turn_context::TurnContext;
use crate::session::turn_recording::Recording;
use crate::session::turn_recording::run_hooks_and_record_input_entries;
use codex_protocol::error::Result as CodexResult;
use codex_thread_store::PersistContext;
use futures::future::BoxFuture;
use tracing::Instrument;
use tracing::trace_span;

pub(super) fn on_admitted(ctx: &TurnContext) {
    if ctx
        .config
        .features
        .enabled(codex_features::Feature::CriticalPathTiming)
        && !matches!(
            ctx.session_source,
            SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
                | SessionSource::SubAgent(SubAgentSource::MemoryConsolidation)
        )
    {
        ctx.turn_timing_state.enable_critical_path();
    }
}

pub(super) async fn run(
    sess: &Arc<Session>,
    ctx: Arc<TurnContext>,
    input: Vec<TurnInput>,
    cancellation: CancellationToken,
) {
    let mut requirements = McpStartupRequirements::default();
    let mut result = async {
        let token = cancellation.child_token();
        let prewarmed_client_session = async {
            sess.start_deferred_mcp_reprojection();
            // Regular-start contributors run once, after the turn is visible and interruptible.
            let preparation = sess
                .emit_turn_start_lifecycle(
                    &ctx,
                    /*token_usage_at_turn_start*/ None,
                    TurnStartPhase::RegularTaskStart,
                )
                .or_cancel(&token)
                .await;
            if preparation.is_err() {
                return SessionStartupPrewarmResolution::Cancelled;
            }
            sess.consume_startup_prewarm_for_regular_turn(&token).await
        }
        .instrument(trace_span!("regular_task.prepare_run_turn"))
        .await;
        let prewarmed_client_session = match prewarmed_client_session {
            SessionStartupPrewarmResolution::Cancelled => {
                let _ = run_hooks_and_record_input_entries(
                    sess,
                    &ctx,
                    &ctx.capture_current_model_info(),
                    Some(&input),
                    /*pending_input*/ &[],
                    Recording::Live(PersistContext::Standard),
                )
                .await;
                return Ok(None);
            }
            SessionStartupPrewarmResolution::Unavailable { .. } => None,
            SessionStartupPrewarmResolution::Ready(prewarmed_client_session) => {
                Some(*prewarmed_client_session)
            }
        };
        if let Some(resolution) = ctx.extension_data.get::<SavedProgramResolution>()
            && let Err(error) = resolution.validate()
        {
            let _ = run_hooks_and_record_input_entries(
                sess,
                &ctx,
                &ctx.capture_current_model_info(),
                Some(&input),
                /*pending_input*/ &[],
                Recording::Live(PersistContext::Standard),
            )
            .await;
            return Err(error);
        }
        sample(
            sess,
            &ctx,
            input,
            &mut requirements,
            prewarmed_client_session,
            token,
        )
        .await
    }
    .instrument(trace_span!("session_task.run"))
    .await;

    while sess
        .finish_attempt(&ctx, result.map(AttemptOutcome::Agent), &cancellation)
        .await
        .is_continue()
    {
        result = sample(
            sess,
            &ctx,
            Vec::new(),
            &mut requirements,
            /*prewarmed_client_session*/ None,
            cancellation.child_token(),
        )
        .await;
    }
}

async fn sample(
    sess: &Arc<Session>,
    ctx: &Arc<TurnContext>,
    input: Vec<TurnInput>,
    requirements: &mut McpStartupRequirements,
    prewarmed_client_session: Option<ModelClientSession>,
    cancellation: CancellationToken,
) -> CodexResult<Option<String>> {
    let span = trace_span!(
        "run_turn",
        conversation.id = %sess.thread_id,
        turn.id = %ctx.sub_id,
    );
    let run: BoxFuture<'_, _> = Box::pin(run_turn(
        Arc::clone(sess),
        Arc::clone(ctx),
        input,
        requirements,
        prewarmed_client_session,
        cancellation,
    ));
    run.instrument(span).await
}
