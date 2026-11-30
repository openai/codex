//! Runs one best-effort GV3 verdict per actor at a time when GV2 requires a fresh verdict.
//! Only preparation and inference are shared. No evidence, client events or feedback are published.

use crate::guardian::routes_approval_policy_to_guardian;
use crate::guardian::runtime::ReviewRuntime;
use crate::guardian_review::ShadowReviewer;
use codex_features::Feature;
use codex_guardian_reviewer::GuardianReviewOutcome;
use codex_guardian_reviewer::ReviewDeadline;
use codex_guardian_reviewer::ReviewHost;
use codex_guardian_reviewer::ReviewerTasks;
use codex_guardian_reviewer::run_before_review_deadline;
use codex_protocol::approvals::GuardianReviewReason;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Default)]
struct ShadowSlot(Arc<Mutex<()>>);

pub(in crate::guardian) fn start(
    live: &ReviewRuntime,
    approval_id: &str,
    reason: GuardianReviewReason,
) {
    // A fresh review cannot be cut short by a late async approval.
    if reason != GuardianReviewReason::FreshRequired {
        return;
    }
    let store = &live.session.services.thread_extension_data;
    let Some(observer) = store.get::<ShadowReviewer>() else {
        return;
    };
    let config = &live.context.turn().config;
    if observer.cancellation.is_cancelled()
        || live.attached_reviewer.is_some()
        || !config.features.enabled(Feature::GuardianV3Shadow)
        || !config.features.enabled(Feature::GuardianV2)
        || !routes_approval_policy_to_guardian(
            live.context.approval_policy,
            live.context.approvals_reviewer,
        )
        // Even an unenforced budget can add reminders to the live agent's prompt.
        || live.session.work_budget().config().is_some()
        || live.validate_action().is_err()
    {
        return;
    }
    let Some(runtime) = store.get::<ReviewerTasks>() else {
        return;
    };
    // The live decision already holds a tracker token until this dispatch completes.
    if live.history_reset.is_cancelled() || runtime.cancellation.is_cancelled() {
        return;
    }
    let slot = store.get_or_init(ShadowSlot::default);
    let Ok(permit) = Arc::clone(&slot.0).try_lock_owned() else {
        tracing::debug!("Guardian shadow reviewer busy");
        return;
    };
    // Admission only. A later intake failure must not cancel this verdict.
    if observer.intake_stopped.is_cancelled() {
        tracing::debug!("Guardian shadow review skipped after intake stopped");
        return;
    }
    let deadline = ReviewDeadline::from_timeout(config.guardian_review_timeout);
    let mut shadow = live.clone();
    shadow.attached_reviewer = Some(Arc::clone(&observer.reviewer));
    shadow.context.review_execution = None;
    let review_id = approval_id.to_owned();
    let cancel =
        crate::exec::cancel_when_either(observer.cancellation.clone(), live.history_reset.clone());
    runtime.tasks.spawn(async move {
        let _cancel_on_drop = cancel.clone().drop_guard();
        let prepared = run_before_review_deadline(deadline, Some(&cancel), async {
            let (request, context) = shadow.approval_inputs().await?;
            shadow
                .prepare_approval(&review_id, request, context, deadline, &cancel)
                .await
        })
        .await;
        let Ok(Ok(mut prepared)) = prepared else {
            tracing::debug!(%review_id, "Guardian shadow preparation failed");
            return;
        };
        let Some(attached) = &mut prepared.attached else {
            return;
        };
        attached.config.spawn_config.feedback_enabled = false;
        // Drive a single attempt to completion, including cancellation and draining the session.
        // A retry could observe instructions that arrived after the live decision.
        let (outcome, _analytics, _evidence) = shadow.attempt(&prepared, deadline, &cancel).await;
        drop(prepared);
        drop(permit);
        match outcome {
            GuardianReviewOutcome::Completed(assessment) => {
                tracing::debug!(%review_id, outcome = ?assessment.outcome, "Guardian shadow verdict");
            }
            GuardianReviewOutcome::Error(error) => {
                tracing::debug!(%review_id, reason = ?error.failure_reason(), "Guardian shadow failure");
            }
            GuardianReviewOutcome::CachedApproval => {}
        }
    });
}
