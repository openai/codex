//! Builds context and samples a captured observation in the background.
//! Successful results require current authorization and review context and a newer sample timestamp.
//! Requests outside every active action's lag allowance stop as superseded, not failed.
//! Expiry also cancels metadata waits before transcript preparation, releasing reservations.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;
use std::time::SystemTime;

use codex_analytics::AnalyticsEventsClient;
use codex_analytics::GuardianV2Event;
use codex_analytics::GuardianV2EventKind;
use codex_core::CodexThread;
use codex_core::GuardianAuthorizationVersion;
use codex_core::GuardianRootSnapshot;
use codex_core::ThreadManager;
use codex_core::config::Config;
use codex_core::context::ContextualUserFragment;
use codex_core::context::GuardianContextMode;
use codex_core::context::GuardianReviewEvidenceFragment;
use codex_core::context::GuardianReviewEvidenceRecord;
use codex_extension_api::ConversationHistorySnapshot;
use codex_extension_api::ExtensionEventSink;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::ExtensionWarning;
use codex_extension_api::McpToolContext;
use codex_extension_api::ResponseItem;
use codex_guardian_context::ContextBudgeting;
use codex_guardian_context::ContextTarget;
use codex_guardian_context::PlannedAction;
use codex_guardian_context::PlannedActionKind;
use codex_guardian_context::PreviousReviews;
use codex_guardian_context::ReviewEvidence;
use codex_guardian_context::render_review_evidence;
use codex_history::RolloutItem;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::models::ContentItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::security_risk::SecurityRiskScore;
use codex_protocol::turn_input::CyberAccessProgram;
use uuid::Uuid;

use super::authorization::ScoreAuthorization;
use super::config::GuardianV2Config;
use super::conversation::ConversationRequest;
use super::conversation::Reservation;
use super::metrics::record_classification;
use super::metrics::record_classification_risk;
use super::metrics::sampler_failure_reason;
use super::sampler::LunaSamplerError;
use super::sampler::LunaSamplingRequest;
use super::score::GuardianV2ScoreProgress;
use super::score::PendingScore;
use super::transcript::ContextInput;
use super::truncation::ClassificationTruncations;
use super::trusted_skills::TrustedSkillInvocations;
use super::trusted_tools::trusted_tool_context;

pub(super) struct Classification {
    pub(super) reservation: Reservation,
    pub(super) probe_comparison: Option<super::probe_shadow::ProbeComparison>,
    pub(super) classification_started_at: Instant,
    pub(super) decisions_sampler: Option<Arc<super::decisions::DecisionsSampler>>,
    pub(super) guardian_config: GuardianV2Config,
    pub(super) score_progress: Arc<GuardianV2ScoreProgress>,
    pub(super) parent_model: Option<Arc<ModelInfo>>,
    pub(super) metrics: Option<Arc<dyn ExtensionMetrics>>,
    pub(super) analytics: Option<Arc<AnalyticsEventsClient>>,
    pub(super) sampled_at: SystemTime,
    pub(super) tool_call_index: usize,
    pub(super) event_sink: Arc<dyn ExtensionEventSink>,
    pub(super) thread_id: String,
    pub(super) turn_id: String,
    pub(super) root_turn_id: Option<String>,
    pub(super) cyber_access_program: Option<CyberAccessProgram>,
    pub(super) parent_response_id: Option<String>,
    pub(super) manager: Arc<ThreadManager>,
    pub(super) thread: Arc<CodexThread>,
    pub(super) config: Arc<Config>,
    pub(super) context_mode: GuardianContextMode,
    pub(super) parent_compaction: Option<ResponseItem>,
    pub(super) max_input_tokens: usize,
    pub(super) call_id: String,
    pub(super) mcp_tool: Option<McpToolContext>,
    pub(super) planned_action: String,
    pub(super) sync_reviews: Vec<Arc<GuardianReviewEvidenceRecord>>,
    pub(super) authorization_version: GuardianAuthorizationVersion,
    pub(super) history: Arc<dyn ConversationHistorySnapshot>,
    pub(super) local_trusted_skill_paths: Vec<String>,
    pub(super) node_repl_images: Vec<ContentItem>,
    pub(super) root_snapshot: Option<GuardianRootSnapshot>,
    pub(super) score_authorization: ScoreAuthorization,
}

enum ClassificationOutcome {
    Scored,
    Superseded,
}

impl Classification {
    #[tracing::instrument(
        name = "guardian_background_scoring",
        level = "debug",
        skip_all,
        fields(
            thread_id = %self.thread_id,
            turn_id = %self.turn_id,
            call_id = %self.call_id,
            tool_call_index = self.tool_call_index,
            context_mode = self.context_mode.as_str(),
            retained_conversation = true,
        )
    )]
    pub(super) async fn run(self) {
        let Self {
            reservation,
            probe_comparison,
            classification_started_at,
            decisions_sampler,
            guardian_config,
            score_progress,
            parent_model,
            metrics,
            analytics,
            sampled_at,
            tool_call_index,
            event_sink,
            thread_id,
            turn_id,
            root_turn_id,
            cyber_access_program,
            parent_response_id,
            manager,
            thread,
            config,
            context_mode,
            parent_compaction,
            max_input_tokens,
            call_id,
            mcp_tool,
            planned_action,
            sync_reviews,
            authorization_version,
            history,
            local_trusted_skill_paths,
            node_repl_images,
            root_snapshot,
            score_authorization,
        } = self;
        let generation = reservation.generation.clone();
        let active = reservation.active.clone();
        let pending_score = PendingScore {
            progress: Arc::clone(&score_progress),
            index: tool_call_index,
            max_lag: guardian_config.max_tool_call_lag,
        };
        let metadata = tokio::select! {
            biased;
            () = pending_score.expired() => None,
            metadata = async {
                let trusted_tool_context = match mcp_tool.as_ref() {
                    Some(tool) => {
                        trusted_tool_context(tool.tool_info(), tool.source(), &manager, &config).await
                    }
                    None => None,
                };
                let root_snapshot = if context_mode != GuardianContextMode::Legacy {
                    Ok(root_snapshot)
                } else {
                    thread.guardian_root_snapshot().await
                };
                (trusted_tool_context, root_snapshot)
            } => Some(metadata),
        };
        // Metadata can become ready in the same poll as expiry. Do not start
        // synchronous transcript preparation for an observation that is already stale.
        let Some((trusted_tool_context, root_snapshot)) =
            metadata.filter(|_| !pending_score.is_expired())
        else {
            record_classification(
                metrics.as_deref(),
                probe_comparison.as_ref(),
                context_mode,
                classification_started_at.elapsed(),
                "superseded",
                /*classification_risk*/ None,
                /*failure_reason*/ None,
            );
            return;
        };
        let Ok(root_snapshot) = root_snapshot else {
            score_progress.fail_closed(sampled_at, tool_call_index);
            record_classification(
                metrics.as_deref(),
                probe_comparison.as_ref(),
                context_mode,
                classification_started_at.elapsed(),
                "failure",
                /*classification_risk*/ None,
                Some("root_evidence_unavailable"),
            );
            return;
        };
        let mut truncations = ClassificationTruncations::default();
        let mut trusted_skills = TrustedSkillInvocations::default();
        for path in local_trusted_skill_paths.iter().chain(
            root_snapshot
                .as_ref()
                .into_iter()
                .flat_map(|snapshot| snapshot.trusted_skill_paths.iter()),
        ) {
            trusted_skills.record(path.clone());
        }
        let trusted_skill_paths = trusted_skills.into_paths();
        let review_context_revision = history.guardian_review_context_revision();
        let root_authorization_version = root_snapshot
            .as_ref()
            .map(|snapshot| snapshot.authorization_version);
        let root_review_context_revision = root_snapshot
            .as_ref()
            .map(|snapshot| snapshot.review_context_revision);

        let score_authorization = ScoreAuthorization {
            root: root_authorization_version,
            root_review_context_revision,
            ..score_authorization
        };
        let action_section = PlannedAction {
            arguments_truncated: false,
            tool_descriptions: None,
            kind: PlannedActionKind::Command {
                json: planned_action.clone(),
            },
            reason: None,
        };
        let review_fragments = sync_reviews
            .iter()
            .filter(|review| {
                review.authorization_version == authorization_version
                    && review.review_context_revision == review_context_revision
                    && review.root_authorization_version == root_authorization_version
                    && review.root_review_context_revision == root_review_context_revision
            })
            .map(|review| {
                let rendered = render_review_evidence(ReviewEvidence {
                    correlation: &review.correlation,
                    decision: &review.decision,
                    action: &review.action,
                    rationale: review.rationale.as_deref(),
                });
                truncations.extend(rendered.truncations);
                codex_guardian_context::PreviousReview {
                    id: review.delivery_id.clone(),
                    fragment: GuardianReviewEvidenceFragment::new(rendered.body)
                        .render()
                        .into_text()
                        .unwrap_or_default(),
                }
            })
            .collect::<Vec<_>>();
        let transcript =
            PreviousReviews::try_from_fragments(review_fragments).and_then(|reviews| {
                let budgeting = if guardian_config.transcript.elastic.is_some() {
                    ContextBudgeting::Elastic
                } else {
                    ContextBudgeting::Fixed
                };
                let retained = history
                    .retained_context()
                    .map(|context| budgeting.retained_message_view(context));
                let answers = retained
                    .as_deref()
                    .map(codex_guardian_context::collect_verified_answer_candidates)
                    .unwrap_or_default();
                let context_input = ContextInput {
                    target: ContextTarget::Async,
                    history: history.as_ref(),
                    root_conversation: root_snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.messages.as_slice())
                        .unwrap_or_default(),
                    root_conversation_candidates: root_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.request_candidates.as_ref()),
                    trusted_user_answers: &answers,
                    planned_action: Some(&action_section),
                    permissions: Some(&score_authorization.permissions),
                    previous_reviews: Some(&reviews),
                    trusted_tool: trusted_tool_context.as_ref(),
                    trusted_skill_paths: &trusted_skill_paths,
                    node_repl_images: Some(&node_repl_images),
                };
                guardian_config.transcript.collect_with_retained(
                    context_input,
                    retained.as_deref(),
                    codex_core::guardian_review::exec_output_matcher(&thread),
                )
            });
        let evidence = match transcript {
            Ok(transcript) => transcript,
            Err(error) => {
                score_progress.fail_closed(sampled_at, tool_call_index);
                record_classification(
                    metrics.as_deref(),
                    probe_comparison.as_ref(),
                    context_mode,
                    classification_started_at.elapsed(),
                    "failure",
                    /*classification_risk*/ None,
                    Some("context_build_error"),
                );
                event_sink.emit_warning(ExtensionWarning {
                    thread_id,
                    turn_id: Some(turn_id),
                    message: format!("Guardian V2 context collection failed: {error}"),
                });
                return;
            }
        };
        drop(history);
        drop(node_repl_images);
        let decisions_comparison_enabled = config
            .features
            .enabled(codex_features::Feature::GuardianV2DecisionsComparison);
        let mut decisions_task = None;
        let mut responses_duration = None;
        let mut failure_reason = "invalid_output";
        let mut classification_risk = None;
        let mut classification_finished_at = None;
        let mut classifier_turn_id = None;
        let result: Result<ClassificationOutcome, String> = async {
            let review_model = if (config.guardian_model_provider.is_some()
                || config.guardian_policy_config.is_none())
                && let Some(parent_model) = parent_model.as_ref()
            {
                Some(codex_core::guardian_policy_model(&thread, &config, Arc::clone(parent_model)).await.map_err(|error| error.to_string())?)
            } else {
                None
            };
            let model_messages = review_model
                .as_deref()
                .map(ResolvedModelMessages::from_model)
                .unwrap_or_else(ResolvedModelMessages::bundled);
            let policy = config.resolve_guardian_policy(model_messages);
            let extra_policy = config.guardian_extra_policy.as_deref().unwrap_or_default();
            let instructions = guardian_config.render_classifier_instructions(policy, extra_policy);
            // Retries keep the classification's inference turn identity.
            let request_turn_id = Uuid::now_v7();
            let sampling = LunaSamplingRequest {
                context_ids: thread.context_ids().clone(),
                cyber_access_program,
                parent_response_id,
                instructions,
                #[cfg(test)]
                input: Vec::new(),
                parent_compaction,
                reasoning_effort: guardian_config.reasoning_effort.clone(),
                parent_turn_id: turn_id.clone(),
                usage: None,
                root_turn_id,
                pending_score: None,
                turn_id: request_turn_id,
            };
            let (ready, score) = tokio::sync::oneshot::channel();
            let request = ConversationRequest {
                evidence,
                sampling,
                max_input_tokens,
                reset_token_limit: guardian_config.async_classifier_conversation_token_limit,
                ready,
                authorization: score_authorization.clone(),
                thread: Arc::clone(&thread),
                metrics: metrics.clone(),
                pending_score: pending_score.clone(),
                sampled_at,
            };
            let mut sampling_started = None;
            if let Some(prepared) = reservation.prepare(request).await {
                classifier_turn_id = Some(request_turn_id.to_string());
                if let Some(decisions_sampler) = decisions_sampler.as_ref() {
                    decisions_task = Some(
                        decisions_sampler.start_conversation_comparison(&prepared.request.input),
                    );
                } else if decisions_comparison_enabled {
                    super::metrics::record_decisions_comparison_outcome(
                        metrics.as_deref(),
                        "skipped",
                        "not_initialized",
                    );
                }
                sampling_started = Some(Instant::now());
                tokio::spawn(prepared.run());
            }
            let result = tokio::select! {
                biased;
                () = pending_score.expired() => Err(LunaSamplerError::Superseded),
                result = score => result.unwrap_or(Err(LunaSamplerError::Superseded)).map(super::sampler::SampledScore::accept),
            };
            // Stop at the usable score, before draining and committing history.
            responses_duration = sampling_started.map(|started| started.elapsed());
            if sampling_started.is_none() && decisions_comparison_enabled {
                super::metrics::record_decisions_comparison_outcome(
                    metrics.as_deref(),
                    "skipped",
                    if matches!(result, Err(LunaSamplerError::Superseded)) {
                        "superseded"
                    } else {
                        "preparation_failed"
                    },
                );
            }

            let output = match result {
                Ok(output) => output,
                Err(LunaSamplerError::Superseded) => {
                    return Ok(ClassificationOutcome::Superseded);
                }
                Err(error) => {
                    failure_reason = sampler_failure_reason(&error);
                    return Err(error.to_string());
                }
            };
            let (action_risk, risk_level) = match output.as_str() {
                "high" => (1.0, "high"),
                "low" => (0.0, "low"),
                _ => return Err("invalid Guardian V2 classification".to_owned()),
            };
            classification_risk = Some(risk_level);
            failure_reason = "action_deserialization_error";
            let score = SecurityRiskScore {
                scores: BTreeMap::from([("action_risk".to_owned(), action_risk)]),
                call_id: Some(call_id.clone()),
                action: Some(
                    serde_json::from_str(&planned_action).map_err(|error| error.to_string())?,
                ),
                sampled_at: Some(sampled_at.into()),
            };
            let current = score_authorization.is_current(&thread).await;
            if !*active.borrow()
                || generation.strong_count() == 0
                || matches!(current, Ok(false))
            {
                return Ok(ClassificationOutcome::Superseded);
            }
            if current.is_err() {
                failure_reason = "root_evidence_unavailable";
                return Err(LunaSamplerError::RootEvidenceUnavailable.to_string());
            }
            let accepted =
                score_progress.publish(score.clone(), score_authorization, tool_call_index);
            tracing::info!(
                %thread_id,
                %turn_id,
                %call_id,
                tool_call_index,
                action_risk = score.scores.get("action_risk").copied(),
                review_threshold = guardian_config.review_threshold,
                sampled_at = ?score.sampled_at,
                accepted,
                "Guardian V2 classification result"
            );
            if !accepted {
                return Ok(ClassificationOutcome::Superseded);
            }
            classification_finished_at = Some(Instant::now());
            record_classification_risk(metrics.as_deref(), output.as_str());
            if guardian_config.persist_scores
                && !config.ephemeral
                && let Err(error) = thread
                    .append_rollout_items(&[RolloutItem::SecurityRiskScore(score)])
                    .await
            {
                tracing::warn!(
                    %thread_id,
                    %turn_id,
                    %call_id,
                    %error,
                    "failed to persist Guardian V2 classification result"
                );
            }
            Ok(ClassificationOutcome::Scored)
        }
        .await;
        if result.is_err() {
            score_progress.fail_closed(sampled_at, tool_call_index);
        }
        let duration = classification_finished_at
            .map(|finished_at: Instant| finished_at.duration_since(classification_started_at))
            .unwrap_or_else(|| classification_started_at.elapsed());
        let outcome = match &result {
            Ok(ClassificationOutcome::Scored) => "success",
            Ok(ClassificationOutcome::Superseded) => "superseded",
            Err(_) => "failure",
        };
        record_classification(
            metrics.as_deref(),
            probe_comparison.as_ref(),
            context_mode,
            duration,
            outcome,
            classification_risk,
            result.is_err().then_some(failure_reason),
        );
        if let Some(analytics) = analytics {
            analytics.track_guardian_v2_event(GuardianV2Event {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                item_id: Some(call_id),
                model: parent_model.as_ref().map(|model| model.slug.clone()),
                occurred_at_ms: codex_analytics::now_unix_millis(),
                kind: GuardianV2EventKind::Classification {
                    guardian_context_mode: context_mode.as_str(),
                    outcome,
                    risk_level: classification_risk,
                    duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                    classifier_turn_id,
                },
            });
        }
        if matches!(result, Ok(ClassificationOutcome::Scored)) {
            truncations.emit(metrics.as_deref());
        }
        if matches!(result, Ok(ClassificationOutcome::Superseded))
            && let Some(task) = decisions_task.take()
        {
            drop(task);
            super::metrics::record_decisions_comparison_outcome(
                metrics.as_deref(),
                "skipped",
                "superseded",
            );
        }
        // Only compare against a score accepted by the authoritative publication path.
        let baseline_risk = if matches!(result, Ok(ClassificationOutcome::Scored)) {
            classification_risk
        } else {
            None
        };
        if let Err(error) = result {
            event_sink.emit_warning(ExtensionWarning {
                thread_id,
                turn_id: Some(turn_id),
                message: format!("Guardian V2 risk scoring failed: {error}"),
            });
        }
        if let Some(decisions_task) = decisions_task {
            super::metrics::record_decisions_comparison(
                decisions_task.finish().await,
                baseline_risk.zip(responses_duration),
                metrics.as_deref(),
            );
        } else if decisions_comparison_enabled
            && let Some(risk) = baseline_risk
            && let Some(metrics) = metrics.as_deref()
        {
            metrics.counter(
                "codex.guardian_v2.decisions_comparison.comparison",
                /*inc*/ 1,
                &[
                    ("comparison", "unavailable"),
                    ("responses", risk),
                    ("decisions", "unavailable"),
                ],
            );
        }
    }
}
