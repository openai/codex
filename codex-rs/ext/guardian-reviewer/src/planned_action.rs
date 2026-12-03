//! Assembles the existing planned-action evidence for synchronous Guardian prompts.
//! The host supplies the resolved reason; action kinds and description bounds stay unchanged.

use crate::GuardianApprovalRequest;
use crate::format_guardian_action_pretty;
use codex_guardian_context::ElasticBudgetConfig;
use codex_guardian_context::ElasticSection;
use codex_guardian_context::GuardianToolDescriptions;
use codex_guardian_context::PlannedAction;
use codex_guardian_context::PlannedActionKind;

pub fn build_guardian_planned_action(
    request: &GuardianApprovalRequest,
    reason: Option<String>,
    enclosing_invocation_id: Option<&str>,
    elastic: Option<&ElasticBudgetConfig>,
) -> anyhow::Result<PlannedAction> {
    let kind = match request {
        GuardianApprovalRequest::NativeToolCall { call, .. } => {
            PlannedActionKind::ToolCall(call.clone())
        }
        GuardianApprovalRequest::NetworkAccess { trigger, .. } => PlannedActionKind::Network {
            json: format_guardian_action_pretty(request)?,
            has_trigger: trigger.is_some(),
        },
        GuardianApprovalRequest::WriteStdin { .. } => PlannedActionKind::TerminalInput {
            json: format_guardian_action_pretty(request)?,
        },
        GuardianApprovalRequest::McpToolCall {
            tool_description,
            connector_description,
            ..
        } => {
            return Ok(PlannedAction::for_mcp(
                crate::guardian_approval_request_to_json(request)?,
                reason,
                enclosing_invocation_id,
                GuardianToolDescriptions::new(
                    tool_description.as_deref(),
                    connector_description.as_deref(),
                ),
                elastic.map(|config| {
                    config
                        .section_limits(ElasticSection::PlannedAction)
                        .max_section_entry_tokens()
                }),
            )?);
        }
        GuardianApprovalRequest::ExecCommand { .. }
        | GuardianApprovalRequest::ApplyPatch { .. }
        | GuardianApprovalRequest::RequestPermissions { .. } => PlannedActionKind::Command {
            json: format_guardian_action_pretty(request)?,
        },
    };
    Ok(PlannedAction {
        kind,
        reason,
        arguments_truncated: false,
        tool_descriptions: None,
    })
}
