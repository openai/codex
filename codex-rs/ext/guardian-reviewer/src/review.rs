//! Owns synchronous review orchestration, reporting and outcome accounting.
//! The host binds the original action, captures evidence and enforces authorization.
//! Async approvals can return while cancelled attempts finish under the parent's task tracker.

use crate::GuardianReviewError;
use crate::GuardianReviewOutcome;
use crate::GuardianReviewSessionLimits;
use crate::ReviewDeadline;
use crate::ReviewDenials;
use crate::ReviewReport;
use crate::ReviewRequest;
use codex_analytics::GuardianReviewAnalyticsResult;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::SynchronousApprovalReviewer;
use codex_guardian_context::CachedApprovalContext;
use codex_protocol::approvals::GuardianReviewReason;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianAssessmentEvent;
use codex_protocol::protocol::GuardianAssessmentOutcome;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::WarningEvent;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;

/// Operations bound to one immutable action and its issuing context.
/// Hosts validate authority, publish supplied events and interrupt only the selected turn;
/// they do not select Guardian outcomes, retry policy or reporting effects.
/// Clones retain the same action and context. A cancelled attempt may keep its host and
/// prepared state alive under the parent's task tracker after approval returns.
pub trait ReviewHost: Clone + Send + Sync + 'static {
    type Prepared: Send + Sync + 'static;
    /// Evidence captured for one completed assessment, never reused by another attempt.
    type Evidence: Send + 'static;
    /// Returns the target's rules, or no evidence when they cannot be resolved.
    fn permissions(&self) -> Option<codex_guardian_context::PermissionContext>;
    /// Captures the turn currently servicing reviews, which may differ from a yielded cell's origin.
    fn servicing_turn(&self) -> impl Future<Output = Option<(String, Arc<ModelInfo>)>> + Send;
    /// Returns the owning turn and optional target item after validating the action.
    fn validate_action(&self) -> Result<(&str, Option<&str>), ReviewDecision>;
    /// Start a shadow and return a guard that cancels it if the live review is interrupted.
    fn start_shadow(
        &self,
        _approval_id: &str,
        _reason: GuardianReviewReason,
    ) -> Option<(DropGuard, crate::CohortSample)> {
        None
    }
    /// Prepares evidence and accounting, with a client event only for supported actions.
    fn prepare(
        &self,
        approval_id: &str,
        reason: GuardianReviewReason,
        deadline: ReviewDeadline,
        cancellation: &CancellationToken,
    ) -> impl Future<Output = Result<(Self::Prepared, ReviewReport), ReviewDecision>> + Send;
    /// Captures fresh authorization evidence and rejects stale approvals for each attempt.
    fn attempt(
        &self,
        prepared: &Self::Prepared,
        deadline: ReviewDeadline,
        cancellation: &CancellationToken,
    ) -> impl Future<
        Output = (
            GuardianReviewOutcome,
            GuardianReviewAnalyticsResult,
            Option<Self::Evidence>,
        ),
    > + Send;
    /// Returns current evidence only while the original action and history remain valid.
    fn cached_approval_context(
        &self,
        prepared: &Self::Prepared,
    ) -> impl Future<Output = Option<CachedApprovalContext>> + Send;
    fn emit(&self, event: EventMsg) -> impl Future<Output = ()> + Send;
    fn record_evidence(
        &self,
        prepared: &Self::Prepared,
        evidence: Self::Evidence,
        event: &GuardianAssessmentEvent,
    ) -> impl Future<Output = ()> + Send;
    fn interrupt(
        &self,
        turn_id: &str,
        warning: EventMsg,
        error: ErrorEvent,
    ) -> impl Future<Output = ()> + Send;
}

/// Cancel the shadow if the pending live review is interrupted or dropped.
/// Once the live outcome is ready, let the shadow finish independently.
async fn run_with_pending_shadow<F: Future>(
    live: F,
    cancellation: &CancellationToken,
    guard: Option<DropGuard>,
) -> F::Output {
    tokio::pin!(live);
    let Some(guard) = guard else {
        return live.await;
    };
    let Some(result) = cancellation.run_until_cancelled(&mut live).await else {
        drop(guard);
        return live.await; // Finish the same live review's cleanup.
    };
    // The outcome and cancellation can become ready in the same poll.
    if !cancellation.is_cancelled() {
        guard.disarm();
    }
    result
}

struct EvaluatedReview<H: ReviewHost> {
    prepared: Arc<H::Prepared>,
    report: ReviewReport,
    outcome: GuardianReviewOutcome,
    analytics: GuardianReviewAnalyticsResult,
    evidence: Option<H::Evidence>,
}

impl<H: ReviewHost> ReviewRequest<'_, H> {
    async fn evaluate(
        &self,
        reason: GuardianReviewReason,
        async_approval: Option<ExtensionFuture<'_, CachedApprovalContext>>,
        deadline: ReviewDeadline,
    ) -> Result<EvaluatedReview<H>, ReviewDecision> {
        let host_deadline = self.host_deadline;
        let (prepared, report) = self
            .host
            .prepare(self.approval_id, reason, deadline, &self.cancellation)
            .await?;
        if let Some(event) = report.started_event() {
            self.host.emit(EventMsg::GuardianAssessment(event)).await;
        }
        let prepared = Arc::new(prepared);
        let cancellation = self.cancellation.child_token();
        let attempts = Arc::new(AtomicI64::new(/*v*/ 0));
        let mut review = Box::pin({
            let host = self.host.clone();
            let prepared = Arc::clone(&prepared);
            let cancellation = cancellation.clone();
            let attempts = Arc::clone(&attempts);
            let telemetry = self.telemetry.clone();
            async move {
                crate::run_with_retry(
                    GuardianReviewSessionLimits {
                        max_attempts: crate::MAX_REVIEW_ATTEMPTS,
                        deadline,
                    },
                    Some(&cancellation),
                    Some(&telemetry),
                    |deadline| {
                        attempts.fetch_add(/*val*/ 1, Ordering::Relaxed);
                        // A cached approval can cancel and move the attempt to a cleanup task.
                        crate::with_root_evidence_limits(
                            host_deadline,
                            &cancellation,
                            host.attempt(&prepared, deadline, &cancellation),
                        )
                    },
                )
                .await
            }
        });
        let (outcome, analytics, evidence) = if let Some(async_approval) = async_approval {
            let validate = async |scored: &CachedApprovalContext| {
                let current = self.host.cached_approval_context(&prepared).await;
                if current.as_ref() != Some(scored) || self.cancellation.is_cancelled() {
                    return Some(GuardianReviewOutcome::Error(GuardianReviewError::Cancelled));
                }
                if deadline.is_elapsed() {
                    return Some(GuardianReviewOutcome::Error(GuardianReviewError::Timeout));
                }
                // A model switch invalidates only the score. Let the original review finish.
                self.thread_store
                    .is_current(&self.model)
                    .then_some(GuardianReviewOutcome::CachedApproval)
            };
            let validated_approval = async {
                let scored = async_approval.await;
                let outcome = validate(&scored).await?;
                Some((scored, outcome))
            };
            tokio::select! {
                biased;
                result = &mut review => result,
                Some((scored, mut outcome)) = validated_approval => {
                    cancellation.cancel();
                    let analytics = if let Some(runtime) = self.thread_store.get::<crate::ReviewerTasks>() {
                        // Keep driving the same attempt: its pool reservation stays held
                        // until it drains, and parent shutdown joins the tracked cleanup.
                        runtime.tasks.spawn(async move { let _ = review.await; });
                        // Final session and usage metadata are not available yet.
                        GuardianReviewAnalyticsResult {
                            attempt_count: attempts.load(Ordering::Relaxed),
                            ..GuardianReviewAnalyticsResult::without_session()
                        }
                    } else {
                        // Inline cleanup can invalidate a previously valid approval.
                        let (_, analytics, _) = review.await;
                        if matches!(outcome, GuardianReviewOutcome::CachedApproval) {
                            outcome = validate(&scored).await.unwrap_or(
                                GuardianReviewOutcome::Error(GuardianReviewError::Cancelled),
                            );
                        }
                        analytics
                    };
                    (outcome, analytics, None)
                }
            }
        } else {
            review.await
        };
        // A timed-out second sample can still return the first denial.
        let denied = matches!(&outcome, GuardianReviewOutcome::Completed(assessment)
            if assessment.outcome == GuardianAssessmentOutcome::Deny);
        // Provider reads stopped during prompt building or validation lose the stop reason.
        let outcome = if host_deadline.is_some() && self.cancellation.is_cancelled() {
            GuardianReviewOutcome::Error(GuardianReviewError::Cancelled)
        } else if !denied && host_deadline.is_some_and(ReviewDeadline::is_elapsed) {
            GuardianReviewOutcome::Error(GuardianReviewError::Timeout)
        } else {
            outcome
        };
        Ok(EvaluatedReview {
            prepared,
            report,
            outcome,
            analytics,
            evidence,
        })
    }
}

impl<H: ReviewHost> SynchronousApprovalReviewer for ReviewRequest<'_, H> {
    #[tracing::instrument(
        name = "guardian_review",
        level = "debug",
        skip_all,
        fields(
            review_id = self.approval_id,
            thread_id = %self.thread_id,
            tool_call_id = self.tool_call_id,
        )
    )]
    fn review<'a>(
        &'a self,
        reason: GuardianReviewReason,
        async_approval: Option<ExtensionFuture<'a, CachedApprovalContext>>,
    ) -> ExtensionFuture<'a, Option<ReviewDecision>> {
        Box::pin(async move {
            if async_approval.is_none() {
                self.telemetry.counter(
                    "codex.guardian.review.route",
                    /*inc*/ 1,
                    &[("route", "required_sync"), ("reason", reason.into())],
                );
            }
            let (guard, baseline) = if self.cancellation.is_cancelled() {
                None
            } else {
                self.host.start_shadow(self.approval_id, reason)
            }
            .unzip();
            let host_deadline = self.host_deadline;
            let deadline =
                host_deadline.unwrap_or_else(|| ReviewDeadline::from_timeout(self.timeout));
            let live = self.evaluate(reason, async_approval, deadline);
            let EvaluatedReview {
                prepared,
                report,
                outcome,
                analytics,
                evidence,
            } = match run_with_pending_shadow(live, &self.cancellation, guard).await {
                Ok(result) => result,
                Err(mut decision) => {
                    if host_deadline.is_some_and(ReviewDeadline::is_elapsed) {
                        decision = ReviewDecision::TimedOut;
                    }
                    if let Some(sample) = baseline {
                        sample.preparation_failed(&decision, deadline);
                    }
                    return Some(decision);
                }
            };
            let completed_at_ms = codex_analytics::now_unix_millis();
            let cached_approval = matches!(outcome, GuardianReviewOutcome::CachedApproval);
            if let Some(sample) = baseline {
                sample.finish(&outcome, &analytics);
            }
            let (completed, elapsed) = report.complete(
                outcome,
                &self.model,
                self.require_guardian,
                analytics,
                completed_at_ms.try_into().unwrap_or_default(),
            );
            tracing::event!(
                target: "codex_otel.log_only",
                tracing::Level::INFO,
                event.name = "codex.guardian_probe_comparison",
                stage = "sync_guardian",
                thread_id = %self.thread_id,
                turn_id = self.turn_id,
                call_id = self.tool_call_id,
                review_id = self.approval_id,
                model = self.model.slug.as_str(),
                guardian_context_mode = completed.analytics.guardian_context_mode.unwrap_or("not_reported"),
                sync_outcome = if cached_approval { "async_approval" } else if completed.assessment_outcome.is_some() { "completed" } else { "failure" },
                sync_decision = match completed.assessment_outcome {
                    Some(GuardianAssessmentOutcome::Allow) => "allow",
                    Some(GuardianAssessmentOutcome::Deny) => "deny",
                    None => "not_reported",
                },
                failure_reason = ?completed.analytics.failure_reason,
                "Guardian probe comparison"
            );
            if self.log_assessments
                && !cached_approval
                && let Some(event) = &completed.event
            {
                self.telemetry
                    .guardian_assessment(event, completed.assessment_outcome);
            }
            report.track(
                self.telemetry,
                self.analytics,
                completed.analytics,
                completed_at_ms,
                elapsed,
            );
            if let Some(message) = completed.warning {
                self.host
                    .emit(EventMsg::GuardianWarning(WarningEvent { message }))
                    .await;
            }
            if completed.assessment_outcome.is_some()
                && let Some(evidence) = evidence
                && let Some(event) = &completed.event
            {
                self.host.record_evidence(&prepared, evidence, event).await;
            }
            if let Some(event) = completed.event {
                self.host.emit(EventMsg::GuardianAssessment(event)).await;
            }
            if cached_approval {
                return Some(self.cached_approval().await);
            }
            if let Some((turn_id, model)) = self.host.servicing_turn().await {
                let denials = ReviewDenials::for_thread(self.thread_store);
                if completed.assessment_outcome == Some(GuardianAssessmentOutcome::Deny) {
                    if let Some(message) = denials.record_denial(&turn_id, &model).await {
                        // The denial window returns a warning only once per turn.
                        self.telemetry.counter(
                            "codex.guardian.denial_limit_reached",
                            /*inc*/ 1,
                            &[],
                        );
                        self.host
                            .interrupt(
                                &turn_id,
                                EventMsg::GuardianWarning(WarningEvent {
                                    message: message.clone(),
                                }),
                                ErrorEvent {
                                    message,
                                    codex_error_info: Some(CodexErrorInfo::TooManyDenials),
                                    misalignment: None,
                                },
                            )
                            .await;
                    }
                } else {
                    denials.record_non_denial(&turn_id).await;
                }
            }
            completed.decision
        })
    }
}

#[cfg(test)]
#[path = "review_tests.rs"]
mod tests;
