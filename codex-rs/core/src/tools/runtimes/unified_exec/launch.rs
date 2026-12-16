//! Reports terminal process-creation failures as command attempts without a process handle.
//! Keep a denied attempt on the open item while the orchestrator decides whether to retry.
//! Session shutdown drains failure publications that outlive the caller.

use super::UnifiedExecRequest;
use crate::session::command_approval::CommandApproval;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::events::ToolEventFailure;
use crate::tools::events::ToolEventStage;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcess;
use codex_protocol::error::CodexErr;
use codex_protocol::error::SandboxErr;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::protocol::ExecCommandSource;
use codex_secrets::redact_command_history;
use codex_utils_path_uri::PathUri;
use std::sync::Arc;
use std::time::Instant;
use tracing::Instrument;

pub(super) async fn with_launch_failure_events(
    launch: impl Future<Output = Result<UnifiedExecProcess, UnifiedExecError>>,
    request: &UnifiedExecRequest<'_>,
    ctx: &ToolCtx,
    command_approval: &mut CommandApproval,
) -> Result<UnifiedExecProcess, ToolError> {
    let req = request.prepared;
    let started_at_ms = crate::turn_timing::now_unix_timestamp_ms();
    let started = Instant::now();
    let mut sandbox_type = None;
    // Only the first attempt can trigger a retry. Once the retry launches,
    // normal execution must own it before we wait for exit or output.
    let result = match launch.await {
        Ok(process) if !command_approval.has_denial() => {
            sandbox_type = process.sandbox_type();
            process.check_for_early_sandbox_denial().await
        }
        result => result,
    };
    // A command can outlive its turn. Only provisioned executors have a Ready report.
    let target = &req.turn_environment;
    let executor_environment_id = target
        .environment()
        .last_ready_info()
        .map(|_| target.selection.environment_id.clone());
    let error = match result {
        Ok(mut process) => {
            process.executor_environment_id = executor_environment_id;
            return Ok(process);
        }
        Err(UnifiedExecError::Cancelled) => return Err(ToolError::Codex(CodexErr::TurnAborted)),
        Err(error) => error,
    };
    if let UnifiedExecError::SandboxDenied { output, .. } = error {
        // Never resolve plugin files outside the sandbox for a denied attempt.
        let cwd = req.cwd.inferred_native_path_string();
        let item = CommandExecutionItem {
            id: ctx.call_id.clone(),
            model_context: Some(ctx.step_context.model_context()),
            sandbox_type,
            executor_environment_id,
            plugin_id: None,
            script_path: None,
            process_id: Some(request.reservation.id().to_string()),
            command: req
                .resolved
                .command
                .iter()
                .map(|arg| redact_command_history(arg))
                .collect(),
            cwd: if redact_command_history(&cwd) == cwd {
                req.cwd.clone()
            } else {
                PathUri::parse("file:///[REDACTED_SECRET]")
                    .map_err(|err| ToolError::Rejected(err.to_string()))?
            },
            parsed_cmd: Vec::new(),
            source: ExecCommandSource::UnifiedExecStartup,
            interaction_input: None,
            status: CommandExecutionStatus::InProgress,
            // The denial snapshot can contain secrets whose labels were truncated.
            aggregated_output: Some("Command denied by sandbox".to_string()),
            exit_code: Some(output.exit_code),
            duration: Some(started.elapsed()),
        };
        command_approval
            .record_denial(
                &ctx.session,
                &ctx.step_context.turn,
                item,
                started_at_ms,
                Arc::clone(request.reservation),
            )
            .await;
        return Err(ToolError::Codex(CodexErr::Sandbox(SandboxErr::Denied {
            output: Box::new(output),
            network_policy_decision: None,
        })));
    }
    // A failed launch cannot replace the result of a command that actually ran.
    let message = error.to_string();
    if command_approval.has_denial() {
        return Err(ToolError::Rejected(message));
    }
    let plugin_attribution = if req.turn_environment.environment().is_remote() {
        let file_system = req
            .turn_environment
            .environment()
            .get_filesystem_without_reconnect();
        ctx.step_context
            .turn
            .plugin_attribution_for_executor_command(
                &req.resolved.command,
                &req.cwd,
                file_system.as_ref(),
            )
            .await
    } else {
        req.cwd.to_abs_path().ok().and_then(|cwd| {
            ctx.step_context
                .turn
                .plugin_attribution_for_command(&req.resolved.command, &cwd)
        })
    };
    // Register before checking closure so shutdown waits for every admitted write.
    let writes = &ctx
        .session
        .services
        .unified_exec_manager
        .startup_publications;
    let write = writes.token();
    if writes.is_closed() {
        return Err(ToolError::Rejected(message));
    }
    let emitter = ToolEmitter::unified_exec(
        &req.resolved.command,
        req.cwd.clone(),
        ExecCommandSource::UnifiedExecStartup,
        /*process_id*/ None,
        plugin_attribution,
    );
    let session = Arc::clone(&ctx.session);
    let step_context = Arc::clone(&ctx.step_context);
    let call_id = ctx.call_id.clone();
    let error = ToolError::Rejected(message.clone());
    // The failure write is registered, so the proposal can release its shutdown token.
    let (proposal_started_at_ms, _) = command_approval.handoff().unzip();
    // Dropping the join handle on cancellation leaves both lifecycle events running.
    let publish = async move {
        let model_context = step_context.model_context();
        let mut event_ctx = ToolEventCtx::new(
            session.as_ref(),
            step_context.turn.as_ref(),
            &step_context.settings.model_info,
            &call_id,
            /*turn_diff_tracker*/ None,
        );
        event_ctx.proposal_started_at_ms = proposal_started_at_ms;
        event_ctx.model_context = Some(&model_context);
        emitter.emit(event_ctx, ToolEventStage::Begin).await;
        emitter
            .emit(
                event_ctx,
                ToolEventStage::Failure(ToolEventFailure::Message(message)),
            )
            .await;
        drop(write);
    };
    if let Err(err) = tokio::spawn(publish.in_current_span()).await {
        tracing::warn!(%err, "failed to publish unified exec launch failure");
    }
    Err(error)
}
