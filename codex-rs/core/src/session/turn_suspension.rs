use super::handlers;
use super::input_queue::PendingInputInFlight;
use super::session::Session;
use crate::state::ActiveTurn;
use crate::state::RunningTurn;
use crate::state::TurnKind;
use crate::thread_manager::AgentTreeShutdownFailure;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::turn_input::SuspendTurnOutcome;
use std::sync::Arc;
use tracing::warn;

pub(super) async fn suspend_turn_and_shutdown(
    session: &Arc<Session>,
    submission_id: String,
) -> CodexResult<SuspendTurnOutcome> {
    let runtime = &session.services.local_agent_runtime;
    // Only the hosted root can defer. Tree suspension already fenced its members.
    let hosted_root = |running: &RunningTurn| {
        running
            .turn_context
            .config
            .multi_agent_v2
            .disable_native_tools
            && runtime.suspension_root().is_none()
    };
    let ready = |running: &RunningTurn| {
        if !hosted_root(running) {
            return running.kind == TurnKind::Regular;
        }
        // A graceful handoff must also preserve mail the sampler took off the queue.
        running.is_recovery_candidate()
            && running
                .turn_context
                .extension_data
                .get::<PendingInputInFlight>()
                .is_none()
    };
    let hosted_context = {
        let active = session.active_turn.lock().await;
        let Some(running) = active.as_ref().and_then(ActiveTurn::running) else {
            return Ok(SuspendTurnOutcome::NotActive);
        };
        if !ready(running) {
            return Ok(SuspendTurnOutcome::UnsupportedTask);
        }
        hosted_root(running).then(|| Arc::clone(&running.turn_context))
    };

    let live_thread = session
        .live_thread_for_persistence("suspend an unfinished root turn")
        .map_err(|error| CodexErr::Fatal(error.to_string()))?;
    // Flush before canceling execution so a persistence failure leaves the original turn running.
    live_thread.flush().await.map_err(|error| {
        CodexErr::Fatal(format!("flush before root turn suspension failed: {error}"))
    })?;

    // A replacement turn has not passed the preflight flush, even if it reused the ID.
    let mut closing = {
        let mut active = session.active_turn.lock().await;
        let Some(active_turn) = active.as_ref() else {
            return Ok(SuspendTurnOutcome::NotActive);
        };
        let Some(running) = active_turn.running() else {
            return Ok(SuspendTurnOutcome::NotActive);
        };
        if !ready(running)
            || hosted_context
                .as_ref()
                .is_some_and(|context| !Arc::ptr_eq(&running.turn_context, context))
        {
            return Ok(SuspendTurnOutcome::UnsupportedTask);
        }
        let turn = active.take().and_then(ActiveTurn::detach).ok_or_else(|| {
            CodexErr::Fatal("accepted root turn suspension had no running task".to_string())
        })?;
        // A late reply can wake an idle root while we save the suspended prompt.
        // Close admission before anyone can observe the empty slot.
        session.shutting_down.cancel();
        turn
    };
    let running = &mut closing.running;
    let turn_id = running.turn_context.sub_id.clone();
    // A suspended turn emits no terminal outcome.
    drop(running.outcome_handoff.take());
    // Normal shutdown records a terminal turn event, preventing another worker from
    // recovering this turn under its original ID. Cancel the turn without that event.
    running.cancellation_token.cancel();
    running
        .turn_context
        .turn_metadata_state
        .cancel_git_enrichment_task();
    let recorded = closing
        .settle_cancelled(session, /*abort_reason*/ None)
        .await;
    let mut running = closing.running;
    drop(running.handle);
    if let Some(context) = hosted_context {
        running
            .pending_input
            .record_agent_mail(session, &context)
            .await;
    }
    session
        .input_queue
        .clear_pending(&closing.state, &closing.prompts, running.pending_input)
        .await;

    // The root turn has stopped without a terminal event. Stop the rest of the tree
    // even if the suspension caller disconnects during cleanup.
    // The host owns the separate tree-cleanup wait and any persistence-writer fencing.
    runtime.request_shutdown();

    // Stop all producers before flushing their final history and closing its writer.
    // If either persistence step fails, do not report success: the current worker
    // retains ownership until worker-failure recovery can take responsibility.
    handlers::shutdown_session_runtime(session).await;
    live_thread.flush().await.map_err(|error| {
        CodexErr::Fatal(format!("flush after root turn suspension failed: {error}"))
    })?;
    live_thread.shutdown().await.map_err(|error| {
        CodexErr::Fatal(format!("close suspended root turn writer failed: {error}"))
    })?;
    recorded?;
    crate::agent::turn_metrics::record_suspension(&running.turn_context);
    // Announce completion only after extension cleanup and writer closure so a
    // replacement worker cannot write the same thread concurrently.
    session
        .deliver_event_raw(Event {
            id: submission_id,
            msg: EventMsg::ShutdownComplete,
        })
        .await;
    Ok(SuspendTurnOutcome::Suspended { turn_id })
}

pub(super) async fn stop_tree_member(session: &Arc<Session>) -> bool {
    let runtime = &session.services.local_agent_runtime;
    let submission_id = super::new_submission_id();
    if let Some(root) = runtime.suspension_root()
        && session.live_thread().is_some()
        && (root == session.thread_id
            || session
                .multi_agent_version()
                .is_some_and(MultiAgentVersion::uses_v2_runtime)
                && session
                    .state
                    .lock()
                    .await
                    .session_configuration
                    .session_source
                    .get_agent_path()
                    .is_some())
    {
        match suspend_turn_and_shutdown(session, submission_id.clone()).await {
            Ok(SuspendTurnOutcome::Suspended { turn_id }) => {
                runtime.record_suspended_turn(session.thread_id, turn_id);
                return true;
            }
            Ok(SuspendTurnOutcome::NotActive | SuspendTurnOutcome::UnsupportedTask) => {}
            Err(error) => {
                runtime.record_shutdown_failure(AgentTreeShutdownFailure::operation_failed(
                    "tree_suspension",
                    "suspend_regular_turn",
                    Some(session.thread_id),
                    "suspension_failed",
                ));
                warn!(thread_id = %session.thread_id, %error, "failed to suspend agent turn");
            }
        }
    }
    handlers::shutdown(session, submission_id).await
}
