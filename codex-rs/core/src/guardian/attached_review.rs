//! Holds the attached reviewer through the verdict. New evidence can wait for the next review.
//! Native retries take a new reservation under the original verdict deadline.
use super::super::*;
use super::PreparedApproval;
use crate::guardian::ShadowTranscript;
use crate::guardian::input_budget::PendingReviewContext;
use crate::guardian::prompt::GuardianTranscriptHistory;
use crate::guardian::review_session::PreparedVerdictTurn;
use crate::guardian::review_session::ReviewTranscript;
use crate::guardian::review_session::collect_prompt;
use crate::guardian::review_session::compose_prompt;
use crate::guardian::review_session::ensure_guardian_followup_reminder;
use crate::guardian::review_session::has_full_transcript;
use crate::guardian::review_session::prepare_verdict_session;
use crate::guardian::review_session::review_turn;
use crate::guardian::review_session::review_turn_start;
use crate::guardian_review::AttachedReviewer;
use crate::guardian_review::PreparedAssessment;
use crate::guardian_review::ReviewPreparationError;
use codex_extension_api::ConversationHistorySnapshot;
use codex_guardian_context::ComposedContext;
use codex_guardian_context::HistoryScope;
use codex_guardian_reviewer::GuardianReviewSessionOutcome;
use codex_guardian_reviewer::SessionDisposition;
use codex_guardian_reviewer::should_retry_guardian_review;
use codex_protocol::user_input::UserInput;
use tokio::sync::Mutex;

#[path = "shadow.rs"]
pub(super) mod shadow;

pub(super) async fn root_history_version(
    parent: &Session,
    reviewer: &dyn AttachedReviewer,
) -> codex_protocol::error::Result<Option<super::RootHistory>> {
    // A hosted worker's authoritative runtime and reset version come from its host.
    if parent.host_guardian_context().is_some() {
        return Ok(parent
            .guardian_root_snapshot()
            .await?
            .as_ref()
            .map(super::root_history_key));
    }
    let Some(root) = reviewer.root_thread().await else {
        return Ok(None);
    };
    Ok(root
        .session
        .guardian_root_history_version()
        .await
        .map(|(id, version)| (id, None, version)))
}

pub(super) struct AttachedApproval {
    provider: Arc<dyn AttachedReviewer>,
    config: GuardianReviewSessionConfig,
    posts_at_start: Option<u64>,
    first: Mutex<Option<Box<dyn PreparedAssessment>>>,
}

impl AttachedApproval {
    pub async fn prepare(
        provider: Arc<dyn AttachedReviewer>,
        parent: &Arc<Session>,
        context: &GuardianReviewContext,
        deadline: ReviewDeadline,
        cancel: &CancellationToken,
    ) -> Result<Self, ReviewPreparationError> {
        let prepare = async {
            let retrieval = provider.retrieval();
            // Text mail cannot replay an encrypted proposal. Reject it before reserving
            // a conversation with a different connector or namespace.
            if matches!(
                retrieval,
                crate::guardian_review::ReviewRetrieval::PersistentShadow(_)
            ) && context.encrypted_mcp_call.is_some()
            {
                return Err(ReviewPreparationError::ReviewerUnavailable);
            }
            let config = guardian_review_session_config(parent, context, retrieval)
                .await
                .map_err(|_| ReviewPreparationError::ReviewerUnavailable)?;
            let reserved =
                Self::reserve(provider.as_ref(), &config, parent, context, cancel).await?;
            Ok(Self {
                provider,
                config,
                posts_at_start: None,
                first: Mutex::new(Some(reserved)),
            })
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ReviewPreparationError::Cancelled),
            _ = deadline.wait() => Err(ReviewPreparationError::PreparationTimedOut),
            result = prepare => result,
        }
    }

    async fn reserve(
        provider: &dyn AttachedReviewer,
        config: &GuardianReviewSessionConfig,
        parent: &Arc<Session>,
        context: &GuardianReviewContext,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn PreparedAssessment>, ReviewPreparationError> {
        let setup = crate::guardian_review::PreparedGuardianContext::prepare(
            parent.clone(),
            context.clone(),
            config.spawn_config.clone(),
            config.reviewer_header_model.clone(),
            &parent.clone_history().await,
            &config.node_repl_policy,
            /*uses_root_evidence*/ false,
        )
        .await
        .map_err(|_| ReviewPreparationError::ReviewerUnavailable)?;
        provider.prepare(&setup, cancel).await
    }

    pub async fn attempt(
        &self,
        parent: &Arc<Session>,
        approval: &PreparedApproval,
        reasons: &ApprovalRequestReasons,
        actor_history: Option<Arc<dyn ConversationHistorySnapshot>>,
        deadline: ReviewDeadline,
        cancel: &CancellationToken,
    ) -> (GuardianReviewOutcome, GuardianReviewAnalyticsResult) {
        let root_error = |error: codex_protocol::error::CodexErr| match error.details() {
            super::CodexErrorDetails::Timeout => GuardianReviewSessionOutcome::TimedOut,
            _ => GuardianReviewSessionOutcome::Aborted,
        };
        let config = &self.config;
        let mut reservation = None;
        let mut analytics = GuardianReviewAnalyticsResult::without_session();
        let mut usage_at_start = None;
        let prepare = async {
            if approval.root_history
                != root_history_version(parent, self.provider.as_ref())
                    .await
                    .map_err(root_error)?
            {
                return Err(GuardianReviewSessionOutcome::Aborted);
            }
            let first = self.first.lock().await.take();
            let model = match first {
                Some(first) => first,
                None => Self::reserve(
                    self.provider.as_ref(),
                    &self.config,
                    parent,
                    &approval.context,
                    cancel,
                )
                .await
                .map_err(|err| GuardianReviewSessionOutcome::PromptBuildFailed(err.into()))?,
            };
            let model = reservation.insert(model);
            let optional = model.take_optional_inputs();
            let runtime = model.runtime();
            analytics = runtime.analytics(
                &config.review_model,
                config.model_info.default_reasoning_level.as_ref(),
                &config.spawn_config.model_provider_id,
                model.session_kind(),
                model.has_prior_review_context(),
            );
            // A shadow sample can answer several callers. Do not charge it to each one.
            let mail = model.shadow_mail();
            if mail.is_none() {
                usage_at_start = Some(runtime.token_usage_baseline().await);
                if model.has_prior_review_context() {
                    ensure_guardian_followup_reminder(runtime, config.deny_threshold_basis_points)
                        .await;
                }
                prepare_verdict_session(
                    runtime,
                    &approval.context,
                    approval.category,
                    &config.node_repl_policy,
                )
                .await
                .map_err(GuardianReviewSessionOutcome::PromptBuildFailed)?;
            }
            let mut shadow = None;
            if let Some(history) = actor_history {
                let scope = if mail.is_some() {
                    HistoryScope::ShadowMail
                } else {
                    HistoryScope::Actor
                };
                let collected = collect_prompt(
                    parent,
                    &approval.context,
                    reasons,
                    &approval.request,
                    &config.spawn_config,
                    GuardianTranscriptHistory::Actor(history.as_ref(), scope),
                    /*reviewed_sequence*/ 0,
                )
                .await
                .map_err(GuardianReviewSessionOutcome::PromptBuildFailed)?;
                // Once the transcript owns the evidence, the shadow can stop
                // pinning the agent's history window while it waits for a verdict.
                drop(history);
                if mail.is_some() {
                    shadow = Some(Arc::new(ShadowTranscript {
                        capture: collected,
                        state: Arc::clone(&runtime.state),
                    }));
                } else {
                    let window = runtime.session.clone_history().await;
                    let reviewer_has_full_transcript = has_full_transcript(&window);
                    let mode = runtime
                        .state
                        .lock()
                        .await
                        .transcript_mode(reviewer_has_full_transcript);
                    let prompt = compose_prompt(
                        &config.spawn_config,
                        &runtime.session,
                        &config.model_info,
                        &window,
                        std::borrow::Cow::Owned(collected),
                        mode,
                    )
                    .await
                    .map_err(GuardianReviewSessionOutcome::PromptBuildFailed)?;
                    let transcript = ReviewTranscript {
                        cursor: prompt.transcript_cursor,
                        reviewer_version: window.history_version(),
                        source: None,
                    };
                    return Ok((
                        runtime,
                        mail,
                        prompt.context,
                        optional,
                        Some(transcript),
                        None,
                    ));
                }
            }
            let action = crate::guardian::prompt::planned_action(
                &approval.request,
                reasons.retry.clone().or_else(|| reasons.approval.clone()),
                Some(&approval.context),
                config.spawn_config.guardian_sync_elastic_budget.as_ref(),
            )
            .map_err(GuardianReviewSessionOutcome::PromptBuildFailed)?;
            let permissions = super::super::super::permissions::for_request(
                &approval.request,
                Some(&approval.context),
            )
            .map_err(GuardianReviewSessionOutcome::PromptBuildFailed)?;
            let action_context = ComposedContext::for_pending_action(
                action,
                permissions.as_ref(),
                config.spawn_config.guardian_context_budgeting(),
                approval.context.native_agent_history_enabled(),
            )
            .map_err(|err| GuardianReviewSessionOutcome::PromptBuildFailed(err.into()))?;
            Ok((runtime, mail, action_context, optional, None, shadow))
        };
        let prepared = run_before_review_deadline(deadline, Some(cancel), prepare).await;
        let result = async {
            let (runtime, mail, action_context, optional, transcript, shadow) = prepared??;
            let (outcome, disposition, included) = if let Some(mail) = mail {
                let review_id = approval.context.review_id.as_deref().ok_or_else(|| {
                    GuardianReviewSessionOutcome::PromptBuildFailed(anyhow::anyhow!(
                        "Missing Guardian review ID"
                    ))
                })?;
                let action = crate::guardian::input_budget::PreparedReviewContext::prepare(
                    action_context,
                    config.spawn_config.guardian_sync_elastic_budget.as_ref(),
                    &[],
                )
                .map_err(|e| GuardianReviewSessionOutcome::PromptBuildFailed(e.into()))?
                .enforce_budget(
                    codex_guardian_context::RequestBudget {
                        max_input_tokens: crate::guardian_review::SHADOW_MAIL_TOKENS,
                        existing_context_tokens: 0,
                    },
                    codex_guardian_context::HistoryTruncation::Preserve,
                )
                .map_err(|_| GuardianReviewSessionOutcome::InputBudgetExceeded)?;
                let outcome = run_before_review_deadline(
                    deadline,
                    Some(cancel),
                    mail.review(
                        review_id,
                        review_turn_start(parent, &approval.context),
                        config.deny_threshold_basis_points,
                        action.into_messages(),
                        shadow,
                    ),
                )
                .await?;
                (outcome, SessionDisposition::Reusable, 0)
            } else {
                let request = review_turn(
                    parent,
                    &approval.context,
                    &config.spawn_config,
                    &config.review_model,
                    // Final admission replaces the turn-start marker with the typed action and permissions.
                    vec![UserInput::Text {
                        text: super::super::super::prompt::GUARDIAN_TRANSCRIPT_START.to_owned(),
                        text_elements: Vec::new(),
                    }],
                    config.deny_threshold_basis_points,
                );
                let turn = PreparedVerdictTurn {
                    request,
                    evidence: PendingReviewContext {
                        context: action_context,
                        optional,
                        elastic: config.spawn_config.guardian_sync_elastic_budget.clone(),
                    },
                    transcript,
                    node_repl_evidence_sequence: None,
                };
                // Let the runner interrupt and drain the turn before it finalizes a provisional denial.
                let (turn, admitted) = runtime
                    .run_sync_verdict(
                        &approval.context,
                        turn,
                        deadline,
                        Some(cancel),
                        &mut analytics,
                    )
                    .await?;
                (turn.outcome, turn.disposition, admitted.unwrap_or_default())
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(GuardianReviewSessionOutcome::Aborted),
                _ = deadline.wait() => {
                    if !outcome.is_recovered_denial() {
                        return Err(GuardianReviewSessionOutcome::TimedOut);
                    }
                }
                root = root_history_version(parent, self.provider.as_ref()) => {
                    if approval.root_history != root.map_err(root_error)? {
                        return Err(GuardianReviewSessionOutcome::Aborted);
                    }
                }
            }
            if let GuardianReviewSessionOutcome::Completed(Ok(Some(response))) = &outcome
                && response.assessment().is_ok()
            {
                if let Some(before) = self.posts_at_start {
                    analytics.context_changed = self.provider.subscribed_post_count() != before;
                }
                analytics.verdict_validated_at = Some(std::time::Instant::now());
            }
            Ok((outcome, disposition, included))
        }
        .await;
        let (outcome, disposition, included) =
            result.unwrap_or_else(|outcome| (outcome, SessionDisposition::Discard, 0));
        let Some(model) = reservation else {
            return (outcome.into(), analytics);
        };
        if let Some(start) = usage_at_start {
            model
                .runtime()
                .record_verdict_usage(&start, &mut analytics)
                .await;
        }
        model
            .runtime()
            .record_failed_review(
                parent,
                &approval.context,
                &approval.request,
                &self.config.review_model.model,
                codex_guardian_reviewer::ReviewFeedbackSettings {
                    enabled: self.config.spawn_config.feedback_enabled,
                    ephemeral: self.config.spawn_config.ephemeral,
                },
                &outcome,
            )
            .await;
        let outcome = GuardianReviewOutcome::from(outcome);
        let disposition = if matches!(outcome, GuardianReviewOutcome::Error(_))
            && !should_retry_guardian_review(&outcome)
        {
            SessionDisposition::Discard
        } else {
            disposition
        };
        model.finish(disposition, included);
        (outcome, analytics)
    }
}
