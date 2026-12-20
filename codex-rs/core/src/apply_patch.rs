use crate::function_tool::FunctionCallError;
use crate::safety::PatchPolicyMatcher;
use crate::safety::SafetyCheck;
use crate::safety::assess_patch_safety;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::sandboxing::ExecApprovalRequirement;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_protocol::protocol::FileChange;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::path::PathBuf;

pub(crate) fn patch_approval_requirement(
    step_context: &StepContext,
    turn_environment: &TurnEnvironment,
    matching: &PatchPolicyMatcher<'_>,
    action: &ApplyPatchAction,
) -> Result<ExecApprovalRequirement, FunctionCallError> {
    match assess_patch_safety(
        action,
        step_context.settings.approval_policy(),
        turn_environment.permission_profile(),
        matching,
    )
    .map_err(|error| {
        FunctionCallError::RespondToModel(format!("failed to check patch permissions: {error}"))
    })? {
        SafetyCheck::AutoApprove => Ok(ExecApprovalRequirement::Skip {
            bypass_sandbox: false,
            proposed_execpolicy_amendment: None,
        }),
        SafetyCheck::AskUser => {
            // Delegate the approval prompt (including cached approvals) to the
            // tool runtime, consistent with how shell/unified_exec approvals
            // are orchestrator-driven.
            Ok(ExecApprovalRequirement::NeedsApproval {
                reason: None,
                proposed_execpolicy_amendment: None,
            })
        }
        SafetyCheck::Reject { reason } => Err(FunctionCallError::RespondToModel(format!(
            "patch rejected: {reason}"
        ))),
    }
}

fn approval_path(path: &PathUri, cwd: &PathUri) -> Result<String, FunctionCallError> {
    // An opaque URI can still have an exact native spelling, such as a
    // POSIX directory called C:. Never approve a lossy replacement.
    LegacyAppPathString::from_inferred_path_uri_exact(path)
        .map(LegacyAppPathString::into_string)
        .or_else(|| cwd.relative_path_to(path))
        .ok_or_else(ambiguous_patch_path)
}

fn ambiguous_patch_path() -> FunctionCallError {
    FunctionCallError::RespondToModel(
        "Patch rejected because the approval cannot represent the file paths unambiguously".into(),
    )
}

pub(crate) fn convert_apply_patch_to_protocol(
    action: &ApplyPatchAction,
) -> Result<HashMap<String, FileChange>, FunctionCallError> {
    let mut result = HashMap::with_capacity(action.changes().len());
    for (path, change) in action.changes() {
        let path = approval_path(path, &action.cwd)?;
        let protocol_change = match change {
            ApplyPatchFileChange::Add { content, .. } => FileChange::Add {
                content: content.clone(),
            },
            ApplyPatchFileChange::Delete { content } => FileChange::Delete {
                content: content.clone(),
            },
            ApplyPatchFileChange::Update {
                unified_diff,
                move_path,
                new_content: _new_content,
            } => FileChange::Update {
                unified_diff: unified_diff.clone(),
                move_path: move_path
                    .as_ref()
                    .map(|path| approval_path(path, &action.cwd).map(PathBuf::from))
                    .transpose()?,
            },
        };
        // Keep the raw spelling. Windows PathBuf treats the two POSIX files
        // named `a/b` and `a\b` as the same key.
        if result.insert(path, protocol_change).is_some() {
            return Err(ambiguous_patch_path());
        }
    }
    Ok(result)
}

#[cfg(test)]
#[path = "apply_patch_tests.rs"]
mod tests;
