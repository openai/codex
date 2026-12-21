//! Each admitted reviewer reports independently. When both return validated verdicts,
//! the second finisher also reports their outcomes and durations for the same action.
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use codex_analytics::GuardianReviewAnalyticsResult;
use codex_otel::SessionTelemetry;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::protocol::ReviewDecision;

use crate::GuardianReviewError;
use crate::GuardianReviewOutcome;
use crate::ReviewDeadline;
use crate::metrics::bool_tag;
use crate::metrics::failure_reason_tag;
use crate::metrics::outcome_tag;

struct Comparison {
    telemetry: SessionTelemetry,
    started: Instant,
    scope: &'static str,
    shadow_variant: &'static str,
    first: OnceLock<Verdict>,
}

#[derive(Clone, Copy)]
struct Verdict {
    version: &'static str,
    outcome: &'static str,
    elapsed: Duration,
    context_changed: bool,
}

/// Reports one side of an admitted comparison, including cancellation on drop.
pub struct CohortSample {
    comparison: Arc<Comparison>,
    version: &'static str,
    reported: bool,
}

impl CohortSample {
    /// Start both clocks together after admission, before either reviewer prepares.
    pub fn start(
        telemetry: &SessionTelemetry,
        category: GuardianScope,
        shadow_variant: &'static str,
        started: Instant,
    ) -> [Self; 2] {
        let comparison = Arc::new(Comparison {
            telemetry: telemetry.clone(),
            started,
            scope: scope_tag(category),
            shadow_variant,
            first: OnceLock::new(),
        });
        ["v2", "v3"].map(|version| Self {
            comparison: Arc::clone(&comparison),
            version,
            reported: false,
        })
    }

    /// Preparation can return a denial when its inner deadline wins the timeout race.
    pub fn preparation_failed(mut self, decision: &ReviewDecision, deadline: ReviewDeadline) {
        let (outcome, reason) = if matches!(decision, ReviewDecision::Abort) {
            ("cancelled", "cancelled")
        } else if matches!(decision, ReviewDecision::TimedOut) || deadline.is_elapsed() {
            ("error", "preparation_timeout")
        } else {
            ("error", "preparation")
        };
        self.report_result(outcome, reason, /*elapsed*/ None);
    }

    pub fn finish(
        mut self,
        result: &GuardianReviewOutcome,
        analytics: &GuardianReviewAnalyticsResult,
    ) {
        let (outcome, reason, elapsed) = match result {
            GuardianReviewOutcome::Completed(assessment) => (
                outcome_tag(Some(assessment.outcome)),
                "none",
                analytics
                    .verdict_validated_at
                    .map(|at| at.duration_since(self.comparison.started)),
            ),
            GuardianReviewOutcome::CachedApproval => ("cached", "none", None),
            GuardianReviewOutcome::Error(GuardianReviewError::Cancelled) => {
                ("cancelled", "cancelled", None)
            }
            GuardianReviewOutcome::Error(error) => (
                "error",
                failure_reason_tag(Some(error.failure_reason())),
                None,
            ),
        };
        self.report_result(outcome, reason, elapsed);
        if let Some(elapsed) = elapsed {
            self.comparison.record_verdict(Verdict {
                version: self.version,
                outcome,
                elapsed,
                context_changed: analytics.context_changed,
            });
        }
    }

    fn report_result(&mut self, outcome: &str, reason: &str, elapsed: Option<Duration>) {
        self.reported = true;
        report(&self.comparison, self.version, outcome, reason, elapsed);
    }
}

impl Drop for CohortSample {
    fn drop(&mut self) {
        if !self.reported {
            self.report_result("cancelled", "cancelled", /*elapsed*/ None);
        }
    }
}

impl Comparison {
    fn record_verdict(&self, verdict: Verdict) {
        // One sample per version. The first leaves its verdict and returns immediately.
        let first = *self.first.get_or_init(|| verdict);
        if first.version == verdict.version {
            return;
        }
        let [live, shadow] = if first.version == "v2" {
            [first, verdict]
        } else {
            [verdict, first]
        };
        let scope = ("scope", self.scope);
        let variant = ("shadow_variant", self.shadow_variant);
        let v2 = ("v2_outcome", live.outcome);
        let v3 = ("v3_outcome", shadow.outcome);
        // GV2 reports revalidation changes, GV3 reports subscribed inbox arrivals.
        let live_changed = ("v2_context_changed", bool_tag(live.context_changed));
        let shadow_changed = ("v3_context_changed", bool_tag(shadow.context_changed));
        let ready = ("v3_ready", bool_tag(shadow.elapsed <= live.elapsed));
        self.telemetry.counter(
            "codex.guardian_v3.shadow.pair",
            /*inc*/ 1,
            &[scope, variant, v2, v3, live_changed, shadow_changed, ready],
        );
        for side in [live, shadow] {
            self.telemetry.record_duration(
                "codex.guardian_v3.shadow.pair.duration_ms",
                side.elapsed,
                &[
                    scope,
                    variant,
                    v2,
                    v3,
                    live_changed,
                    shadow_changed,
                    ("reviewer", side.version),
                ],
            );
        }
    }
}

fn scope_tag(category: GuardianScope) -> &'static str {
    match category {
        GuardianScope::ComputerUse => "computer_use",
        GuardianScope::Shell => "shell",
        GuardianScope::FileChanges => "file_changes",
        GuardianScope::Mcp => "mcp",
        GuardianScope::Network => "network",
        GuardianScope::Permissions => "permissions",
        GuardianScope::NativeTool => "native_tool",
    }
}

fn report(
    comparison: &Comparison,
    version: &str,
    outcome: &str,
    reason: &str,
    elapsed: Option<Duration>,
) {
    let telemetry = &comparison.telemetry;
    let tags = [
        ("reviewer", version),
        ("scope", comparison.scope),
        ("shadow_variant", comparison.shadow_variant),
        ("outcome", outcome),
        ("reason", reason),
    ];
    telemetry.counter("codex.guardian_v3.shadow.review", /*inc*/ 1, &tags);
    if let Some(elapsed) = elapsed {
        telemetry.record_duration(
            "codex.guardian_v3.shadow.review.duration_ms",
            elapsed,
            &tags,
        );
    }
}
