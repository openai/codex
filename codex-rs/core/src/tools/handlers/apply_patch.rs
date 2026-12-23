use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::apply_patch;
use crate::apply_patch::convert_apply_patch_to_protocol;
use crate::environment_selection::ResolveEnvError;
use crate::function_tool::FunctionCallError;
use crate::hook_runtime::PreToolUseContextPolicy;
use crate::hook_runtime::PreToolUseHookResult;
use crate::hook_runtime::run_pre_tool_use_hooks;
use crate::safety::PatchPolicyMatcher;
use crate::safety::PatchSandboxRoute;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::handlers::apply_granted_turn_permissions;
use crate::tools::handlers::apply_patch_spec::create_apply_patch_freeform_tool;
use crate::tools::handlers::selected_executor;
use crate::tools::handlers::updated_hook_command;
use crate::tools::hook_names::HookToolName;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolArgumentDiffConsumer;
use crate::tools::registry::ToolExecutor;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::ToolCtx;
use crate::windows_sandbox::windows_sandbox_level_for_legacy_checks;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchArgs;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::Hunk;
use codex_apply_patch::StreamingPatchParser;
use codex_async_utils::OrCancelExt;
use codex_features::Feature;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyUpdatedEvent;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_sandboxing::policy_transforms::normalize_additional_permissions_with_context;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;

const APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL: Duration = Duration::from_millis(500);

/// Handles freeform `apply_patch` requests and routes verified patches to the
/// selected environment filesystem.
#[derive(Default)]
pub struct ApplyPatchHandler {
    multi_environment: bool,
}

impl ApplyPatchHandler {
    pub(crate) fn new(multi_environment: bool) -> Self {
        Self { multi_environment }
    }
}

#[derive(Default)]
struct ApplyPatchArgumentDiffConsumer {
    parser: StreamingPatchParser,
    last_sent_at: Option<Instant>,
    pending: Option<PatchApplyUpdatedEvent>,
}

impl ToolArgumentDiffConsumer for ApplyPatchArgumentDiffConsumer {
    fn consume_diff(
        &mut self,
        step: &StepContext,
        call_id: String,
        diff: &str,
    ) -> Option<EventMsg> {
        if !step
            .turn
            .config
            .features
            .enabled(Feature::ApplyPatchStreamingEvents)
        {
            return None;
        }

        self.push_delta(step, call_id, diff)
            .map(EventMsg::PatchApplyUpdated)
    }

    fn finish(&mut self) -> Result<Option<EventMsg>, FunctionCallError> {
        self.finish_update_on_complete()
            .map(|event| event.map(EventMsg::PatchApplyUpdated))
    }
}

impl ApplyPatchArgumentDiffConsumer {
    fn push_delta(
        &mut self,
        step: &StepContext,
        call_id: String,
        delta: &str,
    ) -> Option<PatchApplyUpdatedEvent> {
        let hunks = self.parser.push_delta(delta).ok()?;
        if hunks.is_empty() {
            return None;
        }
        let changes = convert_apply_patch_hunks_to_protocol(&hunks);
        let environment_cwd =
            step.resolve_env(self.parser.environment_id())
                .ok()
                .map(|environment| {
                    RegisteredPath::new(
                        environment.selection.environment_id.clone(),
                        environment.cwd().clone(),
                    )
                });
        let event = PatchApplyUpdatedEvent {
            environment_cwd,
            call_id,
            changes,
        };
        let now = Instant::now();
        match self.last_sent_at {
            Some(last_sent_at)
                if now.duration_since(last_sent_at) < APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL =>
            {
                self.pending = Some(event);
                None
            }
            Some(_) | None => {
                self.pending = None;
                self.last_sent_at = Some(now);
                Some(event)
            }
        }
    }

    fn finish_update_on_complete(
        &mut self,
    ) -> Result<Option<PatchApplyUpdatedEvent>, FunctionCallError> {
        self.parser.finish().map_err(|err| {
            FunctionCallError::RespondToModel(format!("failed to parse apply_patch: {err}"))
        })?;

        let event = self.pending.take();
        if event.is_some() {
            self.last_sent_at = Some(Instant::now());
        }
        Ok(event)
    }
}

fn convert_apply_patch_hunks_to_protocol(hunks: &[Hunk]) -> HashMap<String, FileChange> {
    hunks
        .iter()
        .map(|hunk| {
            let path = hunk_source_path(hunk).to_string_lossy().into_owned();
            let change = match hunk {
                Hunk::AddFile { contents, .. } => FileChange::Add {
                    content: contents.clone(),
                },
                Hunk::DeleteFile { .. } => FileChange::Delete {
                    content: String::new(),
                },
                Hunk::UpdateFile {
                    chunks, move_path, ..
                } => FileChange::Update {
                    unified_diff: format_update_chunks_for_progress(chunks),
                    move_path: move_path.clone(),
                },
            };
            (path, change)
        })
        .collect()
}

fn hunk_source_path(hunk: &Hunk) -> &Path {
    match hunk {
        Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } | Hunk::UpdateFile { path, .. } => {
            path
        }
    }
}

fn format_update_chunks_for_progress(chunks: &[codex_apply_patch::UpdateFileChunk]) -> String {
    let mut unified_diff = String::new();
    for chunk in chunks {
        match &chunk.change_context {
            Some(context) => {
                unified_diff.push_str("@@ ");
                unified_diff.push_str(context);
                unified_diff.push('\n');
            }
            None => {
                unified_diff.push_str("@@");
                unified_diff.push('\n');
            }
        }
        for line in &chunk.old_lines {
            unified_diff.push('-');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        for line in &chunk.new_lines {
            unified_diff.push('+');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        if chunk.is_end_of_file {
            unified_diff.push_str("*** End of File");
            unified_diff.push('\n');
        }
    }
    unified_diff
}

fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<PathUri> {
    let mut keys = Vec::new();
    for (path, change) in action.changes() {
        keys.push(path.clone());

        if let ApplyPatchFileChange::Update { move_path, .. } = change
            && let Some(dest) = move_path
        {
            keys.push(dest.clone());
        }
    }

    keys
}

fn write_permissions_for_paths(
    file_paths: &[PathUri],
    matching: &PatchPolicyMatcher<'_>,
) -> io::Result<Option<AdditionalPermissionProfile>> {
    let sandbox_route = matching.sandbox_route;
    let context = &matching.context;
    let mut write_paths = Vec::new();
    for path in file_paths {
        // Skip already-writable targets before deriving parent permissions.
        // Otherwise, a writable directory could grant access to its parent.
        if matching.can_write_path(path)? {
            continue;
        }
        let parent = path
            .parent()
            .or_else(|| match sandbox_route {
                PatchSandboxRoute::Platform(_) => {
                    // Host path rules can recover parents of opaque local paths.
                    // `to_abs_path` verifies that the target round-trips losslessly.
                    path.to_abs_path().ok()?.parent().map(PathUri::from)
                }
                PatchSandboxRoute::ExecutorManaged => None,
            })
            .unwrap_or_else(|| path.clone());
        if !matching.can_write_path(&parent)? {
            write_paths.push(parent);
        }
    }
    write_paths.sort_by_key(PathUri::to_string);
    write_paths.dedup();

    if write_paths.is_empty() {
        return Ok(None);
    }
    let permissions = AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_path_uris(
            Some(vec![]),
            Some(write_paths),
        )),
        ..Default::default()
    };

    Ok(match sandbox_route {
        PatchSandboxRoute::Platform(_) => normalize_additional_permissions(permissions).ok(),
        PatchSandboxRoute::ExecutorManaged => {
            normalize_additional_permissions_with_context(permissions, context).ok()
        }
    })
}

/// Extracts the raw patch text used as the command-shaped hook input for apply_patch.
fn apply_patch_payload_command(payload: &ToolPayload) -> Option<String> {
    match payload {
        ToolPayload::Custom { input } => Some(input.clone()),
        _ => None,
    }
}

impl ToolExecutor<ToolInvocation> for ApplyPatchHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("apply_patch")
    }

    fn spec(&self) -> ToolSpec {
        create_apply_patch_freeform_tool(self.multi_environment)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ApplyPatchHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            environments,
            session,
            step_context,
            cancellation_token,
            tracker,
            call_id,
            tool_name,
            payload,
            ..
        } = invocation;

        let ToolPayload::Custom { input: patch_input } = payload else {
            return Err(FunctionCallError::RespondToModel(
                "apply_patch handler received unsupported payload".to_string(),
            ));
        };
        let turn_environment = selected_executor(&environments, &step_context)?;
        let request = prepare_patch_request(&patch_input, turn_environment, &step_context).await?;
        let tool_ctx = ToolCtx {
            session,
            step_context,
            cancellation_token,
            call_id: call_id.into(),
            tool_name,
        };
        let content = execute_prepared_patch(&request, Some(&tracker), tool_ctx).await?;
        Ok(boxed_tool_output(ApplyPatchToolOutput::from_text(content)))
    }
}

impl CoreToolRuntime for ApplyPatchHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        let ToolPayload::Custom { input } = &invocation.payload else {
            return Err(FunctionCallError::Fatal(
                "expected apply_patch input".to_string(),
            ));
        };
        let args = codex_apply_patch::parse_patch(input).map_err(|err| {
            FunctionCallError::RespondToModel(format!("apply_patch verification failed: {err}"))
        })?;
        let environment = invocation
            .step_context
            .resolve_env(args.environment_id.as_deref())
            .map_err(|err| match err {
                ResolveEnvError::TargetRequired => FunctionCallError::RespondToModel(
                    "Multiple environments are attached. Add `*** Environment ID: <id>` on its own line immediately after `*** Begin Patch` with an ID from `<environment_context>`.".to_string(),
                ),
                err => err.into(),
            })?;
        Ok(ToolEnvironments::single_executor(environment))
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Custom { .. })
    }

    fn create_diff_consumer(&self) -> Option<Box<dyn ToolArgumentDiffConsumer>> {
        Some(Box::<ApplyPatchArgumentDiffConsumer>::default())
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        apply_patch_payload_command(&invocation.payload).map(|command| PreToolUsePayload {
            tool_name: HookToolName::apply_patch(),
            tool_input: serde_json::json!({ "command": command }),
        })
    }

    fn with_updated_hook_input(
        &self,
        invocation: &ToolInvocation,
        updated_input: serde_json::Value,
    ) -> Result<ToolPayload, FunctionCallError> {
        let patch = updated_hook_command(&updated_input)?;
        let args = codex_apply_patch::parse_patch(patch).map_err(|err| {
            FunctionCallError::RespondToModel(format!("apply_patch verification failed: {err}"))
        })?;
        if !patch_targets_environment(
            &args,
            &invocation.step_context,
            invocation.environments.single_id(),
        ) {
            return Err(FunctionCallError::RespondToModel(
                "PreToolUse hook cannot change the tool environment".to_string(),
            ));
        }
        Ok(match &invocation.payload {
            ToolPayload::Custom { .. } => ToolPayload::Custom {
                input: patch.to_string(),
            },
            payload => payload.clone(),
        })
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        let tool_response =
            result.post_tool_use_response(&invocation.call_id, &invocation.payload)?;
        Some(PostToolUsePayload {
            tool_cwd: result.post_tool_use_cwd(),
            tool_name: HookToolName::apply_patch(),
            tool_use_id: invocation.call_id.to_string(),
            parent_tool_use_id: None,
            tool_input: serde_json::json!({
                "command": apply_patch_payload_command(&invocation.payload)?,
            }),
            tool_response,
        })
    }
}

pub(crate) struct InterceptedApplyPatch {
    pub(crate) content: String,
    pub(crate) patch: String,
    pub(crate) cwd: PathUri,
    pub(crate) hook_use_id: String,
}

pub(crate) struct PreparedInterceptedPatch {
    pub(crate) request: ApplyPatchRequest,
    hook_use_id: String,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn intercept_apply_patch(
    command: &[String],
    cwd: &PathUri,
    turn_environment: &TurnEnvironment,
    session: Arc<Session>,
    step_context: Arc<StepContext>,
    cancellation_token: CancellationToken,
    tracker: Option<&SharedTurnDiffTracker>,
    call_id: &str,
    tool_name: &str,
) -> Result<Option<InterceptedApplyPatch>, FunctionCallError> {
    let mut tool_ctx = ToolCtx {
        session,
        step_context,
        cancellation_token,
        call_id: call_id.to_string(),
        tool_name: ToolName::plain(tool_name),
    };
    let Some(prepared) = prepare_intercepted_patch(
        command,
        cwd,
        turn_environment,
        &mut tool_ctx,
        PreToolUseContextPolicy::Publish,
    )
    .await
    .map_err(|error| match error {
        FunctionCallError::RespondToModel(message) => {
            FunctionCallError::FailedBeforeExecution(message)
        }
        error => error,
    })?
    else {
        return Ok(None);
    };
    if tool_ctx.cancellation_token.is_cancelled() {
        return Err(FunctionCallError::Blocked(
            "tool call cancelled".to_string(),
        ));
    }
    let request = prepared.request;
    let content = execute_prepared_patch(&request, tracker, tool_ctx).await?;
    Ok(Some(InterceptedApplyPatch {
        content,
        patch: request.action.patch,
        cwd: request.action.cwd,
        hook_use_id: prepared.hook_use_id,
    }))
}

/// Hooks and shell interception may omit the header, but cannot retarget a bound patch.
fn patch_targets_environment(
    args: &ApplyPatchArgs,
    step: &StepContext,
    registered: Option<&str>,
) -> bool {
    match (args.environment_id.as_deref(), registered) {
        (None, _) => true,
        (Some(name), Some(id)) => step.environment_names.resolve(name) == Some(id),
        (Some(_), None) => false,
    }
}

fn patch_verification_error(error: impl std::fmt::Display) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("apply_patch verification failed: {error}"))
}

pub(crate) async fn prepare_intercepted_patch(
    command: &[String],
    cwd: &PathUri,
    turn_environment: &TurnEnvironment,
    tool_ctx: &mut ToolCtx,
    context_policy: PreToolUseContextPolicy,
) -> Result<Option<PreparedInterceptedPatch>, FunctionCallError> {
    let (mut args, workdir) = match codex_apply_patch::maybe_parse_apply_patch(command, cwd) {
        codex_apply_patch::MaybeApplyPatch::Body { args, workdir } => (args, workdir),
        codex_apply_patch::MaybeApplyPatch::ImplicitInvocation => {
            return Err(patch_verification_error(
                codex_apply_patch::ApplyPatchError::ImplicitInvocation,
            ));
        }
        codex_apply_patch::MaybeApplyPatch::PatchParseError(error) => {
            return Err(patch_verification_error(error));
        }
        codex_apply_patch::MaybeApplyPatch::ShellParseError(error) => {
            tracing::trace!("Failed to parse apply_patch input, {error:?}");
            return Ok(None);
        }
        codex_apply_patch::MaybeApplyPatch::NotApplyPatch => return Ok(None),
    };
    let target = turn_environment.selection.environment_id.as_str();
    if !patch_targets_environment(&args, &tool_ctx.step_context, Some(target)) {
        return Err(FunctionCallError::RespondToModel(
            "apply_patch environment does not match the tool environment".to_string(),
        ));
    }
    let fs = turn_environment.environment().get_filesystem();
    let grants = tool_ctx
        .step_context
        .turn
        .granted_permissions(&turn_environment.selection.environment_id);
    let sandbox = turn_environment.sandbox_context(grants);
    let (patch_cwd, physical_cwd) =
        codex_apply_patch::checked_patch_cwd(cwd, workdir.as_deref(), fs.as_ref(), Some(&sandbox))
            .await
            .map_err(patch_verification_error)?;
    let hook_use_id = uuid::Uuid::now_v7().to_string();
    let tool_cwd = Some(patch_cwd.clone());
    let target_environments = [target];
    // The outer command already passed Bash hooks. Interception performs only this patch.
    let pre_outcome = run_pre_tool_use_hooks(
        &tool_ctx.session,
        &tool_ctx.step_context,
        &hook_use_id,
        Some(&tool_ctx.call_id),
        &PreToolUsePayload {
            tool_name: HookToolName::apply_patch(),
            tool_input: serde_json::json!({ "command": args.patch }),
        },
        tool_cwd,
        &target_environments,
        context_policy,
    )
    .or_cancel(&tool_ctx.cancellation_token)
    .await
    .map_err(|_| FunctionCallError::Blocked("tool call cancelled".to_string()))?;
    match pre_outcome {
        PreToolUseHookResult::Blocked(reason) => {
            return Err(FunctionCallError::Blocked(reason));
        }
        PreToolUseHookResult::Continue {
            updated_input: None,
        } => {}
        PreToolUseHookResult::Continue {
            updated_input: Some(input),
        } => {
            let updated_patch = updated_hook_command(&input)?;
            let updated_args =
                codex_apply_patch::parse_patch(updated_patch).map_err(patch_verification_error)?;
            if !patch_targets_environment(&updated_args, &tool_ctx.step_context, Some(target)) {
                return Err(FunctionCallError::RespondToModel(
                    "PreToolUse hook cannot change the tool environment".to_string(),
                ));
            }
            if updated_patch != args.patch {
                Arc::make_mut(&mut tool_ctx.step_context).mark_hook_input_rewritten();
            }
            args = updated_args;
        }
    }
    args.check_patch_parents(&patch_cwd, &physical_cwd, fs.as_ref(), Some(&sandbox))
        .await
        .map_err(patch_verification_error)?;
    let request =
        prepare_parsed_patch(args, &patch_cwd, turn_environment, &tool_ctx.step_context).await?;
    Ok(Some(PreparedInterceptedPatch {
        request,
        hook_use_id,
    }))
}

pub(crate) async fn prepare_patch_request(
    patch_input: &str,
    turn_environment: &TurnEnvironment,
    step_context: &StepContext,
) -> Result<ApplyPatchRequest, FunctionCallError> {
    let args = codex_apply_patch::parse_patch(patch_input).map_err(patch_verification_error)?;
    prepare_parsed_patch(args, turn_environment.cwd(), turn_environment, step_context).await
}

async fn prepare_parsed_patch(
    args: ApplyPatchArgs,
    cwd: &PathUri,
    turn_environment: &TurnEnvironment,
    step_context: &StepContext,
) -> Result<ApplyPatchRequest, FunctionCallError> {
    let fs = turn_environment.environment().get_filesystem();
    let sandbox = turn_environment.sandbox_context(/*additional_permissions*/ None);
    let action = codex_apply_patch::verify_apply_patch_args(args, cwd, fs.as_ref(), Some(&sandbox))
        .await
        .map_err(patch_verification_error)?;
    prepare_verified_patch(action, turn_environment.clone(), step_context)
}

fn prepare_verified_patch(
    action: ApplyPatchAction,
    turn_environment: TurnEnvironment,
    step_context: &StepContext,
) -> Result<ApplyPatchRequest, FunctionCallError> {
    let sandbox_context = turn_environment.sandbox_context(/*additional_permissions*/ None);
    let policy_context = sandbox_context.policy_context();
    let sandbox_route = if turn_environment.environment().is_remote() {
        PatchSandboxRoute::ExecutorManaged
    } else {
        PatchSandboxRoute::Platform(windows_sandbox_level_for_legacy_checks(
            turn_environment.config().windows_sandbox_type,
            turn_environment.config().windows_sandbox_level,
        ))
    };
    let environment_id = turn_environment.selection.environment_id.as_str();
    let file_paths = file_paths_for_action(&action);
    let granted_permissions = step_context.turn.granted_permissions(environment_id);
    let base_file_system_sandbox_policy = turn_environment
        .permission_profile()
        .file_system_sandbox_policy();
    let file_system_sandbox_policy = effective_file_system_sandbox_policy(
        &base_file_system_sandbox_policy,
        granted_permissions.as_ref(),
    );
    let matching = sandbox_route
        .prepare_matching(&file_system_sandbox_policy, &policy_context)
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "failed to prepare patch permissions: {error}"
            ))
        })?;
    let additional_permissions =
        write_permissions_for_paths(&file_paths, &matching).map_err(|error| {
            FunctionCallError::RespondToModel(format!("failed to check patch permissions: {error}"))
        })?;
    let effective_additional_permissions = apply_granted_turn_permissions(
        step_context,
        &turn_environment,
        turn_environment.cwd(),
        crate::sandboxing::SandboxPermissions::UseDefault,
        additional_permissions,
    );
    let exec_approval_requirement = apply_patch::patch_approval_requirement(
        step_context,
        &turn_environment,
        &matching,
        &action,
    )?;
    let changes = convert_apply_patch_to_protocol(&action)?;
    Ok(ApplyPatchRequest {
        turn_environment,
        action,
        file_paths,
        changes: Arc::new(changes),
        exec_approval_requirement,
        additional_permissions: effective_additional_permissions.additional_permissions,
        permissions_preapproved: effective_additional_permissions.permissions_preapproved,
    })
}
async fn execute_prepared_patch(
    request: &ApplyPatchRequest,
    tracker: Option<&SharedTurnDiffTracker>,
    tool_ctx: ToolCtx,
) -> Result<String, FunctionCallError> {
    let environment_id = &request.turn_environment.selection.environment_id;
    if let Some(tracker) = tracker {
        let step = &tool_ctx.step_context;
        let needs_root = {
            let mut diff = tracker.lock().await;
            diff.update_environment_count(step.environments.turn_environments().count());
            diff.needs_display_root(environment_id)
        };
        if needs_root {
            let roots = crate::session::turn::turn_diff_display_roots(step, environment_id)
                .or_cancel(&tool_ctx.cancellation_token)
                .await
                .map_err(|_| FunctionCallError::Blocked("tool call cancelled".to_string()))?;
            tracker.lock().await.update_environment_display_roots(roots);
        }
    }

    let emitter = ToolEmitter::ApplyPatch {
        changes: Arc::clone(&request.changes),
        auto_approved: matches!(
            request.exec_approval_requirement,
            ExecApprovalRequirement::Skip { .. }
        ),
        cwd: RegisteredPath::new(environment_id.clone(), request.action.cwd.clone()),
    };
    let event_ctx = ToolEventCtx::new(
        tool_ctx.session.as_ref(),
        tool_ctx.step_context.turn.as_ref(),
        &tool_ctx.step_context.settings.model_info,
        &tool_ctx.call_id,
        tracker,
    );
    emitter.begin(event_ctx).await;

    let mut orchestrator = ToolOrchestrator::new();
    let mut runtime = ApplyPatchRuntime::new();
    let result = orchestrator
        .run(&mut runtime, request, &tool_ctx)
        .await
        .map(|result| result.output);
    let (result, delta) = match result {
        Ok(output) => (Ok(output.exec_output), Some(output.delta)),
        Err(error) => (Err(error), Some(runtime.committed_delta().clone())),
    };
    emitter.finish(event_ctx, result, delta.as_ref()).await
}

#[cfg(test)]
#[path = "apply_patch_tests.rs"]
mod tests;
