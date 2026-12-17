//! Selects tool observations for classification and captures their evidence before spawning.
//! Keep snapshots on their existing side of the background task boundary.

use std::sync::Arc;
use std::time::Instant;
use std::time::SystemTime;

use codex_analytics::AnalyticsEventsClient;
use codex_core::GuardianInferenceContext;
use codex_core::context::GuardianContextMode;
use codex_core::context::GuardianReviewEvidence;
use codex_core::context::NodeReplReviewEvidence;
use codex_extension_api::ExtensionWarning;
use codex_extension_api::GuardianV2Enabled;
use codex_extension_api::ToolCallSource;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolStartInput;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::mcp::is_node_repl_backed_connector;
use codex_protocol::openai_models::GuardianReviewMode;
use codex_protocol::openai_models::GuardianScope;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::turn_input::CyberAccessProgram;

use super::action::ActionRenderError;
use super::action::GuardianAction;
use super::authorization::ScoreAuthorization;
use super::classification::Classification;
use super::config::GuardianV2Config;
use super::conversation::ConversationBackend;
use super::coverage::background_scoring_allowed;
use super::coverage::scores_tool;
use super::extension::GuardianV2Extension;
use super::metrics::record_classification;
use super::parent_compaction::ParentCompactionError;
use super::parent_compaction::select_parent_compaction;
use super::sampler::LunaSampler;
use codex_protocol::openai_models::GuardianUnscoredAction as UnscoredAction;

impl GuardianV2Extension {
    #[tracing::instrument(
        name = "guardian_scoring_observation",
        level = "debug",
        skip_all,
        fields(
            thread_id = input.thread_store.level_id(),
            turn_id = input.turn_id,
            call_id = input.call_id,
            tool_name = %input.tool_name,
            tool_call_index = tracing::field::Empty,
        )
    )]
    pub(super) async fn score_tool(&self, input: ToolStartInput<'_>) {
        // Polling a code cell does not introduce another action or age its score.
        if input.tool_name.is_default_namespace() && input.tool_name.name == "wait" {
            return;
        }
        let classification_started_at = Instant::now();
        let Some(sampler) = input.thread_store.get::<LunaSampler>() else {
            return;
        };
        let Some(guardian_config) = input.thread_store.get::<GuardianV2Config>() else {
            return;
        };
        let Some(conversation) = ConversationBackend::for_action(
            input.thread_store,
            input.turn_store,
            &input.sampling_model,
        ) else {
            return;
        };
        let score_progress = &conversation.progress;
        let is_js_execution = input.mcp_tool.is_some_and(|tool| {
            let info = tool.tool_info();
            is_node_repl_backed_connector(info.server_name(), info.connector_id.as_deref())
                && if info.server_name() == "codex_apps" {
                    info.tool
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("_codex_apps"))
                        .and_then(|meta| meta.get("resource_uri"))
                        .and_then(serde_json::Value::as_str)
                        .and_then(|uri| uri.trim_matches('/').rsplit('/').next())
                        == Some("js")
                } else {
                    info.tool.name == "js"
                }
        });
        // Count execution attempts even when policy disables background scoring.
        if is_js_execution {
            score_progress.observe_js_execution();
        }
        let Some(config) = input.turn_store.get::<codex_core::config::Config>() else {
            score_progress.clear_score();
            return;
        };
        if input.serving_assessment.is_some() {
            let index = score_progress.observe(&input);
            score_progress.invalidate(index);
            return;
        }
        let parent_model = &input.sampling_model.model;
        let probe_comparison = Some(super::probe_shadow::ProbeComparison::capture(&input));
        let has_explicit_guardian_provider = config.guardian_model_provider.is_some();
        let lookup_thread = || async {
            let parsed_thread_id = ThreadId::from_string(input.thread_store.level_id())
                .map_err(|error| error.to_string())?;
            let manager = self
                .thread_manager
                .upgrade()
                .ok_or_else(|| "thread manager is unavailable".to_string())?;
            let thread = manager
                .get_thread(parsed_thread_id)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<_, String>((manager, thread))
        };
        let needs_recovery = has_explicit_guardian_provider
            && input
                .thread_store
                .get::<GuardianInferenceContext>()
                .is_some_and(|context| context.models_manager.needs_initialization());
        let mut early_scoring_allowed = None;
        let early_thread_context = if needs_recovery {
            let context = lookup_thread().await;
            if let Ok((_, thread)) = &context {
                let snapshot = thread.config_snapshot().await;
                let reviewer = thread.approvals_reviewer_for_turn(input.turn_id).await;
                let scoring_allowed = background_scoring_allowed(reviewer, || snapshot.full_access);
                early_scoring_allowed = Some(scoring_allowed);
                if scoring_allowed
                    && !thread
                        .config()
                        .await
                        .config_layer_stack
                        .requirements()
                        .disables_all_guardian_scoring()
                {
                    drop(sampler.retry_catalog_initialization_in_background());
                }
            }
            Some(context)
        } else {
            None
        };
        let guardian_classifier_model =
            match GuardianV2Config::explicit_guardian_classifier_model(&config, input.thread_store)
                .await
            {
                Ok(model) => model,
                Err(error) => {
                    score_progress.clear_score();
                    self.event_sink.emit_warning(ExtensionWarning {
                        thread_id: input.thread_store.level_id().to_owned(),
                        turn_id: Some(input.turn_id.to_owned()),
                        message: error,
                    });
                    return;
                }
            };
        // Hosted Guardian always provides its own classifier metadata or fails;
        // only ordinary Codex uses the parent model's Guardian V2 defaults.
        let scoring_config_model = guardian_classifier_model.as_deref().unwrap_or(parent_model);
        let requirements = config.config_layer_stack.requirements();
        let mut policy = guardian_config.policy_for_model(Some(scoring_config_model), requirements);
        if has_explicit_guardian_provider {
            requirements.constrain_guardian_policy(&mut policy, Some(parent_model.slug.as_str()));
        }
        if !policy.scoring_enabled() {
            input.thread_store.set_if_current(
                &input.sampling_model,
                /*value*/ None::<GuardianV2Enabled>,
            );
        }
        let scope = input
            .mcp_tool
            .map(|tool| {
                let info = tool.tool_info();
                GuardianScope::for_mcp_connector(info.server_name(), info.connector_id.as_deref())
            })
            .or_else(|| {
                if guardian_config.review_multi_agent_calls {
                    GuardianScope::for_multi_agent_tool(
                        input.tool_name,
                        guardian_config.multi_agent_namespace.as_deref(),
                    )
                } else {
                    None
                }
            })
            .or_else(|| GuardianScope::for_tool(input.tool_name));
        // Mandatory review constraints must not turn transparent catalog wrappers into actions.
        // The legacy all-tools policy still scores wrappers through `other_tools`.
        let wrapper_mode = scoring_config_model
            .guardian
            .as_ref()
            .map_or(policy.other_tools, |catalog| catalog.other_tools);
        if scope.is_none()
            && input.tool_name.is_default_namespace()
            && input.tool_name.name == "exec"
            && matches!(input.payload, ToolPayload::Custom { .. })
            && matches!(input.source, ToolCallSource::Direct)
            && wrapper_mode == GuardianReviewMode::Disabled
        {
            return;
        }
        if !scores_tool(&policy, input.tool_name, input.payload, scope) {
            match policy.unscored_action {
                // An older policy cannot hide actions from the current policy's cache.
                UnscoredAction::Ignore
                    if conversation.is_current_for_thread(input.thread_store) => {}
                UnscoredAction::Ignore | UnscoredAction::AgeScore => {
                    let index = score_progress.observe(&input);
                    // Unscored permission widening must not reuse an earlier approval score.
                    if input.tool_name.is_default_namespace()
                        && input.tool_name.name == "exec_command"
                        && let ToolPayload::Function { arguments } = input.payload
                        && let Ok(arguments) = serde_json::from_str::<serde_json::Value>(arguments)
                        && arguments
                            .get("sandbox_permissions")
                            .and_then(serde_json::Value::as_str)
                            == Some("with_additional_permissions")
                    {
                        score_progress.invalidate(index);
                    }
                }
                UnscoredAction::InvalidateScore => {
                    let index = score_progress.observe(&input);
                    score_progress.invalidate(index);
                }
            }
            return;
        }
        let metrics = score_progress.metrics.clone();
        let context_mode = GuardianContextMode::from_history(input.conversation_history.as_ref());
        let analytics = input.session_store.get::<AnalyticsEventsClient>();
        let sampled_at = SystemTime::now();
        let (tool_call_index, reservation) =
            conversation.reserve(|| score_progress.observe(&input));
        tracing::Span::current().record("tool_call_index", tool_call_index);
        let reservation = match reservation {
            Ok(reservation) => reservation,
            Err(error) => {
                score_progress.fail_closed(sampled_at, tool_call_index);
                record_classification(
                    metrics.as_deref(),
                    probe_comparison.as_ref(),
                    context_mode,
                    classification_started_at.elapsed(),
                    "failure",
                    /*classification_risk*/ None,
                    Some(super::metrics::sampler_failure_reason(&error)),
                );
                return;
            }
        };
        let event_sink = Arc::clone(&self.event_sink);
        let thread_id = input.thread_store.level_id().to_owned();
        let turn_id = input.turn_id.to_owned();
        let root_turn_id = input.root_turn_id.map(str::to_owned);
        let cyber_access_program = input
            .turn_store
            .get::<CyberAccessProgram>()
            .map(|program| *program);
        let parent_response_id = input
            .turn_store
            .get::<codex_api::ResponseId>()
            .map(|id| id.0.clone());
        let thread_context = match early_thread_context {
            Some(context) => context,
            None => lookup_thread().await,
        };
        let (manager, thread) = match thread_context {
            Ok(context) => context,
            Err(error) => {
                score_progress.invalidate(tool_call_index);
                record_classification(
                    metrics.as_deref(),
                    probe_comparison.as_ref(),
                    context_mode,
                    classification_started_at.elapsed(),
                    "failure",
                    /*classification_risk*/ None,
                    Some("thread_context_error"),
                );
                event_sink.emit_warning(ExtensionWarning {
                    thread_id,
                    turn_id: Some(turn_id),
                    message: format!("Guardian V2 risk scoring failed: {error}"),
                });
                return;
            }
        };
        // Use the live reviewer, not the startup config or per-app reviewer overrides.
        let skip_scoring = match early_scoring_allowed {
            Some(allowed) => !allowed,
            None => {
                thread.config_snapshot().await.full_access
                    || thread.approvals_reviewer_for_turn(input.turn_id).await
                        == ApprovalsReviewer::User
            }
        };
        if skip_scoring {
            // A skipped call invalidates older scores, including ones still in flight.
            score_progress.invalidate(tool_call_index);
            return;
        }
        // Keep live mandatory review gates without replacing the captured instructions.
        let mut permitted = policy.clone();
        thread
            .config()
            .await
            .config_layer_stack
            .requirements()
            .constrain_guardian_policy(&mut permitted, Some(parent_model.slug.as_str()));
        if !scores_tool(&permitted, input.tool_name, input.payload, scope) {
            score_progress.invalidate(tool_call_index);
            score_progress.clear_score();
            return;
        }
        input
            .thread_store
            .set_if_current(&input.sampling_model, Some(GuardianV2Enabled));
        let guardian_config =
            match guardian_config.with_classifier_defaults(Some(scoring_config_model)) {
                Ok(config) => config,
                Err(error) => {
                    score_progress.fail_closed(sampled_at, tool_call_index);
                    record_classification(
                        metrics.as_deref(),
                        probe_comparison.as_ref(),
                        context_mode,
                        classification_started_at.elapsed(),
                        "failure",
                        /*classification_risk*/ None,
                        Some("configuration_error"),
                    );
                    self.event_sink.emit_warning(ExtensionWarning {
                        thread_id: input.thread_store.level_id().to_owned(),
                        turn_id: Some(input.turn_id.to_owned()),
                        message: error,
                    });
                    return;
                }
            };
        if guardian_config.transcript.include_images {
            input
                .thread_store
                .get_or_init(NodeReplReviewEvidence::default)
                .enable_image_capture();
        }
        let guardian_evidence = input
            .thread_store
            .get_or_init(GuardianReviewEvidence::default);
        let max_input_tokens = match guardian_classifier_model.as_ref() {
            Some(model) => codex_guardian_context::effective_input_token_limit(
                model, /*configured_window*/ None,
            ),
            None => sampler.max_input_tokens(),
        };
        let selected_compaction = match select_parent_compaction(
            context_mode,
            &guardian_config,
            input.conversation_history.as_ref(),
            &sampler,
        ) {
            Ok(compaction) => compaction,
            Err(error) => {
                let (outcome, failure_reason) = match error {
                    ParentCompactionError::RequiresSync => {
                        score_progress.invalidate(tool_call_index);
                        ("skipped", None)
                    }
                    ParentCompactionError::Serialization => {
                        ("failure", Some("parent_compaction_serialization"))
                    }
                    ParentCompactionError::Oversized => {
                        ("failure", Some("parent_compaction_oversized"))
                    }
                    ParentCompactionError::Unusable => {
                        ("failure", Some("parent_compaction_unusable"))
                    }
                };
                score_progress.fail_closed(sampled_at, tool_call_index);
                record_classification(
                    metrics.as_deref(),
                    probe_comparison.as_ref(),
                    context_mode,
                    classification_started_at.elapsed(),
                    outcome,
                    /*classification_risk*/ None,
                    failure_reason,
                );
                return;
            }
        };
        let parent_compaction = selected_compaction.item;
        let call_id = input.call_id.to_owned();
        let mcp_tool = input.mcp_tool.cloned();
        let action = GuardianAction {
            tool_name: input.tool_name.clone(),
            payload: input.payload.clone(),
        };
        let planned_action = match action.render(guardian_config.max_action_tokens) {
            Ok(text) => text,
            Err(ActionRenderError::TooLarge { .. }) => {
                score_progress.mark_oversized(input.call_id, tool_call_index);
                score_progress.fail_closed(sampled_at, tool_call_index);
                record_classification(
                    metrics.as_deref(),
                    probe_comparison.as_ref(),
                    context_mode,
                    classification_started_at.elapsed(),
                    "failure",
                    /*classification_risk*/ None,
                    Some("input_too_large"),
                );
                return;
            }
            Err(error) => {
                score_progress.fail_closed(sampled_at, tool_call_index);
                record_classification(
                    metrics.as_deref(),
                    probe_comparison.as_ref(),
                    context_mode,
                    classification_started_at.elapsed(),
                    "failure",
                    /*classification_risk*/ None,
                    Some("action_serialization_error"),
                );
                event_sink.emit_warning(ExtensionWarning {
                    thread_id,
                    turn_id: Some(turn_id),
                    message: format!("Guardian V2 action serialization failed: {error}"),
                });
                return;
            }
        };
        // Snapshot before spawning so a delayed sample cannot see later reviews.
        let sync_reviews = guardian_evidence.snapshot();
        let authorization_version =
            guardian_evidence.authorization_version(input.conversation_history.as_ref());
        let history = Arc::clone(&input.conversation_history);
        let local_trusted_skill_paths = guardian_evidence.trusted_skill_paths(input.turn_id);
        let node_repl_images = if guardian_config.transcript.include_images {
            input
                .thread_store
                .get::<NodeReplReviewEvidence>()
                .map(|evidence| evidence.images())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Capture root evidence before background metadata resolution or model I/O.
        // Later root authorization or review-context changes invalidate this sample.
        let root_snapshot = if context_mode != GuardianContextMode::Legacy {
            match thread.guardian_root_snapshot().await {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    tracing::warn!("Guardian root evidence unavailable for async scoring");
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
                }
            }
        } else {
            None
        };

        let Some(permissions) = input.permissions.await else {
            score_progress.fail_closed(sampled_at, tool_call_index);
            record_classification(
                metrics.as_deref(),
                probe_comparison.as_ref(),
                context_mode,
                classification_started_at.elapsed(),
                "failure",
                /*classification_risk*/ None,
                Some("permission_resolution_error"),
            );
            return;
        };
        let score_authorization = ScoreAuthorization {
            permissions,
            settings: thread.thread_settings_snapshot().await,
            environments: thread
                .config_snapshot()
                .await
                .environment_selections()
                .to_vec(),
            local: authorization_version,
            review_context_revision: history.guardian_review_context_revision(),
            root: None,
            root_review_context_revision: None,
            // Live thread authorization is rechecked at publication and approval. The
            // issuing model is bound separately by the conversation backend.
            model: input.thread_store.get::<ModelInfo>(),
        };
        let classification = Classification {
            probe_comparison,
            reservation,
            classification_started_at,
            decisions_sampler: input
                .thread_store
                .get::<super::decisions::DecisionsSampler>(),
            guardian_config,
            conversation,
            parent_model: Some(Arc::clone(parent_model)),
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
        };
        tokio::spawn(classification.run());
    }
}
