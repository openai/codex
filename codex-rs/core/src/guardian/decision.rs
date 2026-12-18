//! Calls the decision extension for each approval and enforces host constraints.
//! The synchronous service captures one action; no outcome is stored by tool-call ID.

use codex_analytics::IncompleteReason;
use codex_async_utils::THREAD_STACK_SIZE_BYTES;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::protocol::ReviewDecision;
use std::sync::Arc;
use tokio::sync::oneshot;

use super::ApprovalRequestReasons;
use super::GuardianApprovalRequest;
use super::GuardianReviewContext;
use super::GuardianReviewOptions;
use super::runtime::ReviewAction;
use super::runtime::ReviewRuntime;
use crate::session::session::Session;

pub(crate) fn spawn_approval_decision(
    session: Arc<Session>,
    context: impl Into<GuardianReviewContext>,
    review_id: String,
    request: impl Into<super::ReviewAction>,
    reasons: ApprovalRequestReasons,
    options: GuardianReviewOptions,
) -> oneshot::Receiver<Option<ReviewDecision>> {
    let context: GuardianReviewContext = context.into();
    let request: ReviewAction = request.into();
    let (tx, rx) = oneshot::channel();
    let runtime = session.services.runtime_handle.clone();
    let decision = decide_approval(session, context, review_id, request, reasons, options);
    let spawn_result = std::thread::Builder::new()
        .name("codex-approval-review".to_string())
        .stack_size(THREAD_STACK_SIZE_BYTES)
        .spawn(move || {
            let decision = runtime.block_on(decision);
            let _ = tx.send(decision);
        });
    if let Err(err) = spawn_result {
        tracing::error!(%err, "failed to spawn automatic approval review worker");
    }
    rx
}

/// `None` requests the existing user flow. No contributor is never an implicit allow.
/// Both metric sinks use the originating turn retained by the review context.
pub(crate) fn decide_approval(
    session: Arc<Session>,
    context: impl Into<GuardianReviewContext>,
    review_id: String,
    request: impl Into<ReviewAction>,
    reasons: ApprovalRequestReasons,
    mut options: GuardianReviewOptions,
) -> futures::future::BoxFuture<'static, Option<ReviewDecision>> {
    let mut context: GuardianReviewContext = context.into();
    let request: ReviewAction = request.into();
    // Bind the invocation before scheduling. Async review cleanup can outlive
    // the decision, but must not extend the time blocking this tool.
    let review_timing = if context
        .turn()
        .config
        .features
        .enabled(codex_features::Feature::CriticalPathTiming)
    {
        // Network display identity differs from its owning tool invocation. Keep
        // timing correlation separate from the reviewer's existing provenance.
        let timing_call_id = match &request.request {
            Ok(GuardianApprovalRequest::NetworkAccess { trigger, .. }) => {
                trigger.as_ref().map(|trigger| trigger.call_id.as_str())
            }
            Ok(
                GuardianApprovalRequest::ExecCommand { .. }
                | GuardianApprovalRequest::WriteStdin { .. }
                | GuardianApprovalRequest::ApplyPatch { .. }
                | GuardianApprovalRequest::McpToolCall { .. }
                | GuardianApprovalRequest::NativeToolCall { .. }
                | GuardianApprovalRequest::RequestPermissions { .. },
            )
            | Err(_) => request.tool_call_id.as_deref(),
        };
        let timing = timing_call_id.and_then(|call_id| {
            context
                .turn()
                .turn_timing_state
                .direct_tool_timings
                .start_review_for_turn(call_id, &context.turn().sub_id)
        });
        if timing.is_none() {
            context
                .turn()
                .turn_timing_state
                .invalidate_critical_path(&[IncompleteReason::UnattributedReview]);
        }
        timing
    } else {
        None
    };
    // A network decision can outlive its original tool timer. Keep overlapping
    // Code Mode stages incomplete for the decision's full lifetime.
    let network_review = matches!(
        &request.request,
        Ok(GuardianApprovalRequest::NetworkAccess { .. })
    );
    let review_blocker = (network_review || review_timing.is_none()).then(|| {
        session
            .services
            .critical_path_blockers
            .start(IncompleteReason::UnattributedReview)
    });
    context.review_execution = review_timing
        .as_ref()
        .and_then(codex_direct_tool_timing::ToolBlockingTimingGuard::review_execution);
    Box::pin(async move {
        let _review_timing = review_timing;
        let _review_blocker = review_blocker;
        let (_, history_reset) = session.history_reset().await;
        let cancellation = match options.external_cancel.take() {
            Some(external) => crate::exec::cancel_when_either(external, history_reset.clone()),
            None => history_reset.child_token(),
        };
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let turn = context.turn();
        turn.extension_data.insert_arc(Arc::clone(&turn.config));
        let live_config = session.get_config().await;
        let mcp_requirements = (matches!(
            request.request,
            Ok(GuardianApprovalRequest::McpToolCall { .. })
        ) || (request.request.is_err()
            && matches!(
                request.category,
                GuardianScope::Mcp | GuardianScope::ComputerUse
            )))
        .then(|| turn.config.config_layer_stack.requirements());
        // Live requirements can harden review. MCP also keeps any mandatory
        // restrictions from the policy captured for its issuing turn.
        let requirements = [
            Some(live_config.config_layer_stack.requirements()),
            mcp_requirements,
        ];
        let model_requires_review = requirements.iter().flatten().any(|requirements| {
            requirements.auto_review_required_for_model(&context.model_info.slug)
        });
        let require_guardian = options.require_guardian
            || model_requires_review
            || requirements.iter().flatten().any(|requirements| {
                requirements
                    .approvals_reviewer
                    .can_set(&ApprovalsReviewer::User)
                    .is_err()
            });
        let has_full_access = context.environments().has_full_access(
            context.approval_policy,
            &turn.config.permissions.effective_permission_profile(),
        );
        let requires_encrypted_review = require_guardian && context.encrypted_mcp_call.is_some();
        let full_access = has_full_access && !requires_encrypted_review;
        let attached_reviewer = if full_access {
            None
        } else {
            session
                .services
                .thread_extension_data
                .get::<Arc<dyn crate::guardian_review::AttachedReviewer>>()
                .map(|reviewer| Arc::clone(reviewer.as_ref()))
        };
        let mut require_synchronous_review = options.require_synchronous_review
            || context.hook_rewrote_input
            || attached_reviewer.is_some();
        let host_deadline = session.host_guardian_context().map(|_| {
            codex_guardian_reviewer::ReviewDeadline::from_timeout(
                turn.config.guardian_review_timeout,
            )
        });
        if !require_synchronous_review && let Some(assessment) = &context.serving_assessment {
            let permissions = request.request.as_ref().ok().and_then(|request| {
                super::permissions::for_environment(&context, request.target_environment_id()).ok()
            });
            require_synchronous_review = !assessment.authorization.local.retained_context_complete
                || permissions.as_ref() != Some(&assessment.authorization.permissions)
                || !codex_guardian_reviewer::with_root_evidence_limits(
                    host_deadline,
                    &cancellation,
                    super::ScoreAuthorization::for_session(
                        &session,
                        &assessment.authorization.permissions,
                    ),
                )
                .await
                .is_ok_and(|current| assessment.authorization == current);
            // MCP prepares the call after the response is scored. The score must
            // also match the rules of the server that will handle the call.
            if !require_synchronous_review
                && let Ok(GuardianApprovalRequest::McpToolCall {
                    prompt_permissions: Some((environment_id, sandbox)),
                    ..
                }) = &request.request
            {
                let owner_permissions =
                    super::permissions::for_mcp_environment(environment_id, sandbox).ok();
                require_synchronous_review =
                    owner_permissions.as_ref() != Some(&assessment.authorization.permissions);
            }
        }
        let retried = reasons.retry.is_some();
        let request = Arc::new(request);
        // Capture the actor before the live verdict releases the pending call.
        let capture = attached_reviewer.is_some()
            || session
                .services
                .thread_extension_data
                .get::<crate::guardian_review::ShadowReviewer>()
                .is_some_and(|shadow| shadow.replay_actor_history);
        let captured_actor_history = if capture {
            Some(session.conversation_history_snapshot().await)
        } else {
            None
        };
        let decision = codex_guardian_reviewer::ReviewRequest {
            model: Arc::clone(&context.model_info),
            turn_id: &turn.sub_id,
            serving_assessment: context.serving_assessment.as_ref().map(|value| value.requires_review),
            host: ReviewRuntime {
                attached_reviewer,
                captured_actor_history,
                session: Arc::clone(&session),
                history_reset: history_reset.clone(),
                context: context.clone(),
                request: Arc::clone(&request),
                reasons,
                options,
            },
            approval_id: &review_id,
            tool_call_id: request.tool_call_id.as_deref(),
            action: request.action.as_ref().ok(),
            thread_id: session.thread_id,
            thread_store: &session.services.thread_extension_data,
            turn_store: &turn.extension_data,
            category: request.category,
            approval_policy: context.approval_policy,
            approvals_reviewer: context.approvals_reviewer,
            require_guardian,
            require_synchronous_review,
            model_requires_review,
            async_enabled: turn.config.features.enabled(codex_features::Feature::GuardianV2),
            retried,
            escalated_exec: matches!(&request.request, Ok(GuardianApprovalRequest::ExecCommand { sandbox_permissions, .. }) if sandbox_permissions.requires_escalated_permissions()),
            full_access,
            cancellation: cancellation.clone(),
            timeout: turn.config.guardian_review_timeout,
            host_deadline,
            telemetry: &turn.session_telemetry,
            log_assessments: turn.config.otel.guardian_assessment_logging_enabled(),
            analytics: &session.services.analytics_events_client,
            metrics: Some(crate::session::extension_metrics::from_session_telemetry(
                turn.session_telemetry.clone(),
            )),
        }
        .decide(&session.services.extensions)
        .await;
        // Enforce cancellation after extension callbacks too, including cached decisions.
        if history_reset.is_cancelled() || cancellation.is_cancelled() {
            Some(ReviewDecision::Abort)
        } else {
            decision
        }
    })
}
