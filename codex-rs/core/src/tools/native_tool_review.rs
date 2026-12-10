//! Builds native requests for recorded and live review. Only live review gates dispatch.

use crate::function_tool::FunctionCallError;
use crate::guardian::GuardianApprovalRequest;
use crate::guardian::GuardianReviewContext;
use crate::guardian::GuardianReviewOptions;
use crate::guardian::new_guardian_review_id;
use crate::guardian::spawn_approval_decision;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::sandboxing::ApprovalRequestReasons;
use codex_analytics::GuardianApprovalRequestSource;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ReviewDecision;

pub(crate) fn prepare_native_review_request(
    invocation: &ToolInvocation,
) -> Result<GuardianApprovalRequest, FunctionCallError> {
    let ToolPayload::Function { arguments } = &invocation.payload else {
        return Err(FunctionCallError::RespondToModel(
            "Native review requires a function call".to_owned(),
        ));
    };
    let mut item = invocation
        .native_call
        .as_deref()
        .cloned()
        .unwrap_or_else(|| ResponseItem::FunctionCall {
            id: None,
            name: invocation.tool_name.name.clone(),
            namespace: invocation.tool_name.namespace.clone(),
            arguments: arguments.clone(),
            call_id: invocation.call_id.to_string(),
            encrypted_content: None,
            status: None,
            encrypted_function_args: matches!(
                invocation.source,
                ToolCallSource::DirectPlaintextMessage | ToolCallSource::CodeMode { .. }
            )
            .then(Vec::new),
            internal_chat_message_metadata_passthrough: None,
        });
    if let ResponseItem::FunctionCall {
        arguments: reviewed_arguments,
        encrypted_content,
        ..
    } = &mut item
        && reviewed_arguments != arguments
    {
        // A hook rewrite invalidates replay of the original call, but not encrypted argument fields.
        reviewed_arguments.clone_from(arguments);
        *encrypted_content = None;
    }
    Ok(GuardianApprovalRequest::NativeToolCall {
        id: invocation.call_id.to_string(),
        call: Box::new(item),
    })
}

pub(crate) async fn review(invocation: &ToolInvocation) -> Result<(), FunctionCallError> {
    let request = prepare_native_review_request(invocation)?;
    let context = GuardianReviewContext::from(&invocation.step_context);
    // Native tool review has no user-approval fallback. An unsuccessful required review must stop dispatch.
    let require_guardian = codex_guardian_reviewer::routes_approval_policy_to_guardian(
        context.approval_policy,
        context.approvals_reviewer,
    );
    let decision = spawn_approval_decision(
        invocation.session.clone(),
        context,
        new_guardian_review_id(),
        request,
        ApprovalRequestReasons::default(),
        GuardianReviewOptions {
            require_guardian,
            require_synchronous_review: true,
            plugin_attribution_override: None,
            approval_request_source: GuardianApprovalRequestSource::MainTurn,
            external_cancel: Some(invocation.cancellation_token.clone()),
        },
    )
    .await
    .map_err(|_| {
        FunctionCallError::RespondToModel("automatic approval review did not complete".to_owned())
    })?;
    match decision {
        None | Some(ReviewDecision::Approved | ReviewDecision::ApprovedForSession) => Ok(()),
        Some(ReviewDecision::Denied { rejection }) => {
            Err(FunctionCallError::RespondToModel(rejection))
        }
        Some(ReviewDecision::TimedOut) => Err(FunctionCallError::RespondToModel(
            codex_prompts::ResolvedModelMessages::from_model(
                &invocation.step_context.settings.model_info,
            )
            .auto_review()
            .timeout_instructions
            .to_owned(),
        )),
        Some(ReviewDecision::Abort) => Err(FunctionCallError::RespondToModel(
            "automatic approval review was cancelled".to_owned(),
        )),
        Some(
            ReviewDecision::ApprovedExecpolicyAmendment { .. }
            | ReviewDecision::ApprovedMcpPolicyAmendment
            | ReviewDecision::NetworkPolicyAmendment { .. },
        ) => Err(FunctionCallError::RespondToModel(
            "automatic approval review returned an unsupported decision".to_owned(),
        )),
    }
}
