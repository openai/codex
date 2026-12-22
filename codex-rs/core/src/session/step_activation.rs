//! Restricted updates to a running turn's immutable settings snapshots.

use super::environment::ensure_configs_stay_owner_provided;
use super::environment::environment_has_full_disk_write;
use super::environment::validate_environment_configs;
use super::session::Session;
use super::session::SessionConfiguration;
use super::step_settings::ResolvedStepSettings;
use super::step_settings::StepSettingsConstraints;
use super::step_settings::StepSettingsUpdate;
use super::turn_context::TurnContext;
use super::turn_context::publish_next_step_settings;
use crate::config::Config;
use crate::config::ConstraintResult;
use crate::environment_selection::validate_environment_ids_and_cwds;
use crate::exec_policy::AllowPrefixRules;
use crate::state::ActiveTurn;
use crate::state::RunningTurn;
use crate::state::TurnState;
use codex_features::Feature;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::GuardianV2ModelConfig;
use codex_protocol::openai_models::GuardianV2TranscriptModelConfig;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::Mutex;

mod confirmed;
pub(crate) use confirmed::ProposedSettings;
pub(crate) use confirmed::SettingsDestination;
pub(crate) use confirmed::SettingsOutcome;
pub use confirmed::ThreadSettingsPersistence;
pub(crate) use confirmed::await_settings_host;

/// Temporary restrictions while approvals and Guardian still read the admitted
/// `TurnContext`. Ordinary live authorization is validated separately. Remove
/// these restrictions as their consumers migrate to captured step settings.
pub(super) fn check_legacy_turn_safety(
    turn_context: &TurnContext,
    current: &ResolvedStepSettings,
    destination: &ResolvedStepSettings,
    live_config: &Config,
) -> Result<(), String> {
    let stack = &live_config.config_layer_stack;
    let requirements = stack.requirements();
    let required_review = requirements
        .auto_review_required_for_model(destination.selected_collaboration_mode().model());
    let admitted_required_review = turn_context
        .config
        .config_layer_stack
        .requirements()
        .auto_review_required_for_model(&turn_context.model_info().slug);
    let ignored_models = stack
        .requirements_toml()
        .auto_review
        .as_ref()
        .and_then(|review| review.ignore_rules.as_ref());
    let ignores_prefix_rules = |model: &ModelInfo| {
        model.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)
            || ignored_models.is_some_and(|models| models.contains(&model.slug))
    };

    // Approval policy and required-model classification still have consumers
    // using the originating turn. The reviewer is captured separately.
    if destination.constrained_approval_policy() != current.constrained_approval_policy()
        || destination.approval_policy() != turn_context.approval_policy()
    {
        return Err("the destination changes the admitted approval policy".to_string());
    }
    if required_review
        != requirements
            .auto_review_required_for_model(current.selected_collaboration_mode().model())
        || required_review != admitted_required_review
    {
        return Err("the destination changes model-required approval authority".to_string());
    }
    // Command approval continues to use TurnContext::allow_prefix_rules.
    if ignores_prefix_rules(&destination.model_info) != ignores_prefix_rules(&current.model_info)
        || ignores_prefix_rules(&destination.model_info)
            != (turn_context.allow_prefix_rules() == AllowPrefixRules::IgnoreForCyberModel)
    {
        return Err("the destination changes the admitted prefix-rule policy".to_string());
    }

    check_legacy_model_safety(
        turn_context.model_info(),
        &current.model_info,
        &destination.model_info,
        &turn_context.config,
        live_config,
    )
}

/// Model-owned portion of the temporary legacy-turn safety check. Ordinary
/// model metadata may differ so diagnostics can expose unmigrated consumers.
fn check_legacy_model_safety(
    admitted: &CatalogModel,
    current: &CatalogModel,
    destination: &CatalogModel,
    admitted_config: &Config,
    live_config: &Config,
) -> Result<(), String> {
    if admitted.origin == ModelOrigin::Synthetic || current.origin == ModelOrigin::Synthetic {
        return Err("the active model has only fallback metadata".to_string());
    }
    if destination.origin == ModelOrigin::Synthetic {
        return Err("the destination model has only fallback metadata".to_string());
    }
    let retained_models = [admitted, current];
    // The Guardian reviewer extension still selects its circuit-breaker
    // policy from the admitted model's Cyber classification.
    let destination_is_cyber =
        destination.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER);
    if retained_models.iter().any(|model| {
        (model.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)) != destination_is_cyber
    }) {
        return Err("the destination changes the admitted Guardian rejection policy".to_string());
    }
    // TurnMetadataState pins both node REPL flags. Guardian prompt/evidence
    // construction also reads node_repl_auto_review_required from the turn.
    if retained_models.iter().any(|model| {
        model.computer_use_review_required() != destination.computer_use_review_required()
    }) {
        return Err(
            "the destination changes the admitted node REPL review requirement".to_string(),
        );
    }
    if retained_models
        .iter()
        .any(|model| model.guardian != destination.guardian)
    {
        return Err("the destination changes the admitted Guardian coverage".to_string());
    }
    if retained_models
        .iter()
        .any(|model| model.node_repl_disabled != destination.node_repl_disabled)
    {
        return Err(
            "the destination changes the admitted node REPL availability restriction".to_string(),
        );
    }
    // guardian::review::guardian_review_session_config and Guardian V2 still
    // select the reviewer from the retained parent metadata.
    if retained_models
        .iter()
        .any(|model| model.auto_review_model_override != destination.auto_review_model_override)
    {
        return Err("the destination changes the explicit Guardian reviewer model".to_string());
    }

    if (admitted_config.features.enabled(Feature::GuardianV2) || destination.guardian.is_some())
        && admitted_config.features.enabled(Feature::GuardianApproval)
    {
        let classification_settings =
            |model: &ModelInfo| -> GuardianV2ModelConfig {
                let mut settings = model
                    .model_messages
                    .as_ref()
                    .and_then(|messages| messages.guardian_v2.clone())
                    .unwrap_or_default();
                // The legacy mode is accepted for compatibility but no longer selects behavior.
                settings.async_classifier_mode = None;
                // Guardian uses the classifier instructions from the step that issued the call.
                settings.classifier_instructions = None;
                // Missing and empty transcript records supply the same defaults.
                if settings.transcript.as_ref().is_some_and(|transcript| {
                    *transcript == GuardianV2TranscriptModelConfig::default()
                }) {
                    settings.transcript = None;
                }
                settings
            };
        let destination_settings = classification_settings(destination);
        if retained_models
            .iter()
            .any(|model| classification_settings(model) != destination_settings)
        {
            return Err(
                "the destination changes the admitted Guardian V2 classification settings"
                    .to_string(),
            );
        }
    }

    // guardian_review_session_config and Guardian V2 can fall back to parent
    // metadata if their preferred reviewer is unavailable, including after a
    // catalog refresh. V1 uses the admitted config; V2 can use the live config.
    // An unchanged explicit reviewer override prevents both fallback paths.
    if destination.auto_review_model_override.is_none() {
        let destination_model_messages = ResolvedModelMessages::from_model(destination);
        let destination_auto_review = destination_model_messages.auto_review();
        let retained_model_messages =
            retained_models.map(|model| ResolvedModelMessages::from_model(model));
        let retained_auto_review = retained_model_messages
            .each_ref()
            .map(ResolvedModelMessages::auto_review);
        if retained_auto_review.iter().any(|auto_review| {
            auto_review.node_repl_policy != destination_auto_review.node_repl_policy
        }) {
            return Err(
                "the destination changes the Guardian parent-fallback node REPL policy".to_string(),
            );
        }
        for config in [admitted_config, live_config] {
            let destination_policy = config.resolve_guardian_policy(destination_model_messages);
            if retained_model_messages.iter().any(|model_messages| {
                config.resolve_guardian_policy(*model_messages) != destination_policy
            }) {
                return Err(
                    "the destination changes the Guardian parent-fallback policy".to_string(),
                );
            }
        }
        let destination_template = destination_auto_review.policy_template.trim_end();
        if retained_auto_review
            .iter()
            .any(|auto_review| auto_review.policy_template.trim_end() != destination_template)
        {
            return Err(
                "the destination changes the Guardian parent-fallback policy template".to_string(),
            );
        }
    }
    Ok(())
}

/// The running task and the settings its next model request will use.
pub(crate) struct LiveTurn {
    pub(crate) turn: Arc<TurnContext>,
    // A later turn can reuse the context. Each slot installs at most one execution.
    turn_state: Weak<Mutex<TurnState>>,
    pub(crate) current: Arc<ResolvedStepSettings>,
    pub(crate) subagent_limit: Option<usize>,
}

impl LiveTurn {
    // A single before value must describe both this turn and later turns.
    pub(crate) fn matches_chat_effort(&self, chat: &CollaborationMode) -> bool {
        let current = self.current.selected_collaboration_mode();
        current.model() == chat.model()
            && current.settings.reasoning_effort == chat.settings.reasoning_effort
    }

    pub(super) fn running_mut<'a>(
        &self,
        active: &'a mut ActiveTurn,
    ) -> Option<&'a mut RunningTurn> {
        if self.turn_state.as_ptr() != Arc::as_ptr(&active.turn_state) {
            return None;
        }
        active
            .running_mut()
            .filter(|running| !running.cancellation_token.is_cancelled())
    }
}

impl Session {
    pub(crate) async fn live_turn_settings(&self, turn_id: &str) -> Option<LiveTurn> {
        let active = self.active_turn.lock().await;
        let active = active.as_ref()?;
        let running = active.running()?;
        let turn = &running.turn_context;
        if turn.sub_id != turn_id || running.cancellation_token.is_cancelled() {
            return None;
        }
        // Read both values under the same lock used to apply a proposal.
        Some(LiveTurn {
            turn: Arc::clone(turn),
            turn_state: Arc::downgrade(&active.turn_state),
            current: turn.next_step_settings(),
            subagent_limit: match turn.multi_agent_version {
                MultiAgentVersion::Disabled => None,
                version => self
                    .services
                    .local_agent_runtime
                    .subagent_limit(&turn.config, version),
            },
        })
    }

    /// Only the captured task receives this update. Later spawns can inherit
    /// its new settings. Existing children and future root turns are unchanged.
    pub(super) async fn apply_turn_settings(
        &self,
        turn_id: &str,
        update: TurnSettingsUpdate,
    ) -> TurnSettingsUpdateOutcome {
        let updates_model_settings = update.model.is_some()
            || update.effort.is_some()
            || update.summary.is_some()
            || update.service_tier.is_some();
        let requires_model_switching = updates_model_settings
            || (update.approvals_reviewer.is_none()
                && update.environments.is_none()
                && update.request_country.is_none());
        if requires_model_switching && !self.features.enabled(Feature::StepModelSwitching) {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "turn settings updates require the step_model_switching feature"
                    .to_string(),
            };
        }

        let Some(target) = self.live_turn_settings(turn_id).await else {
            return TurnSettingsUpdateOutcome::TargetUnavailable;
        };
        let turn_context = &target.turn;
        let current = &target.current;
        if updates_model_settings && super::cyber_fallback::is_retrying(turn_context) {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "Wait for the retry to finish before changing models.".into(),
            };
        }
        if update.service_tier.is_some()
            && let Some(reason) = crate::agent::host::service_tier_override_rejection(self)
        {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: reason.into(),
            };
        }
        if update
            .model
            .as_ref()
            .is_some_and(|model| *model != current.model_info.slug)
            && turn_context
                .extension_data
                .get::<crate::agent::helper_daybreak::SavedIntent>()
                .is_some()
        {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "Change the model on the next turn when using a saved Daybreak choice"
                    .to_string(),
            };
        }
        let TurnSettingsUpdate {
            request_country,
            approvals_reviewer,
            environments: environment_requests,
            model,
            effort,
            summary,
            service_tier,
        } = update;
        let environments = environment_requests.map(|requests| {
            TurnEnvironmentSelection::select_all(requests, &self.services.selected_capability_roots)
        });
        let updates_step_settings =
            updates_model_settings || approvals_reviewer.is_some() || request_country.is_some();
        let update = StepSettingsUpdate {
            request_country,
            approvals_reviewer,
            model,
            effort,
            reasoning_summary: summary,
            service_tier,
            ..Default::default()
        };
        // Build the proposed model and reviewer settings.
        // Apply only the fields the caller supplied to the settings captured above. The task can
        // progress, finish, or be cancelled while this awaits; we don't hold the update locks here.
        let prepared = if updates_step_settings {
            let current_environments = self.services.turn_environments.selections();
            let proposed = environments.as_deref().unwrap_or(&current_environments);
            self.prepare_step_settings_activation(turn_context, current, &update, proposed)
                .await
                .map(Some)
        } else {
            Ok(None)
        };

        // Validate the environment configuration supplied in the update.
        let environment_config_validation = environments.as_deref().map(|environments| {
            validate_environment_configs(
                environments,
                &self.features,
                turn_context.config.spawn_environment_ids.as_deref(),
            )
        });

        // Confirm the task we originally targeted is still running.
        let (mut active, state) = self.lock_active_with(&self.state).await;
        let Some(running) = active
            .as_mut()
            .and_then(|active| target.running_mut(active))
        else {
            return TurnSettingsUpdateOutcome::TargetUnavailable;
        };
        // Client submissions are serialized, but a confirmed tool call can
        // publish while another update is resolving its model outside the lock.
        if !Arc::ptr_eq(current, &running.turn_context.next_step_settings()) {
            return TurnSettingsUpdateOutcome::Rejected {
                reason: "Turn settings changed concurrently. Retry the update.".into(),
            };
        }
        let updated_settings = match prepared {
            Ok(settings) => settings,
            Err(reason) => return TurnSettingsUpdateOutcome::Rejected { reason },
        };
        let candidate_settings = updated_settings.as_ref().unwrap_or(current.as_ref());

        // Recheck the latest rules before applying the update.
        // Managed requirements can change during model lookup. Keep the live authorization and
        // safety checks together with applying the update under state and active_turn; no model
        // lookup or other preparation runs under these locks.
        // Environment configuration can arrive before its executor connects. If this update
        // omits environments, use what the running turn's manager knows now.
        let current_environments = self.services.turn_environments.selections();
        let proposed = environments.as_deref().unwrap_or(&current_environments);
        let validation = (|| {
            if let Some(configs) = environment_config_validation {
                validate_environment_ids_and_cwds(
                    &self.services.turn_environments.environment_manager(),
                    proposed
                        .iter()
                        .map(|selection| (selection.environment_id.as_str(), &selection.cwd)),
                )
                .map_err(|error| error.to_string())?;
                ensure_configs_stay_owner_provided(&current_environments, proposed)
                    .map_err(|error| error.to_string())?;
                configs.map_err(|error| error.to_string())?;
            }
            self.validate_active_step_settings(
                turn_context,
                candidate_settings,
                &state.session_configuration,
                proposed,
            )
            .map_err(|error| error.to_string())?;
            // Neither a reviewer nor an environment change changes model-owned authority.
            if requires_model_switching {
                check_legacy_turn_safety(
                    turn_context,
                    current,
                    candidate_settings,
                    &state.session_configuration.original_config_do_not_use,
                )?;
            }
            Ok::<_, String>(())
        })();
        if let Err(reason) = validation {
            return TurnSettingsUpdateOutcome::Rejected { reason };
        }

        // Save changed settings first. The manager then installs any new environment list before
        // waking waiting work. The next step cannot read either until we release this lock.
        if let Some(settings) = updated_settings {
            if settings.model_info.slug != current.model_info.slug {
                let store = &self.services.thread_extension_data;
                store.insert_arc(Arc::clone(&settings.model_info));
                if let Some(source) = store.get::<super::turn_context::PredictionSource>() {
                    source.invalidate_for_model_switch(&running.turn_context.sub_id);
                }
            }
            publish_next_step_settings(running, settings);
        }
        if environments.is_some() {
            self.services.turn_environments.update_selections(proposed);
        }
        TurnSettingsUpdateOutcome::Applied
    }

    async fn prepare_step_settings_activation(
        &self,
        turn_context: &TurnContext,
        current: &ResolvedStepSettings,
        update: &StepSettingsUpdate,
        environments: &[TurnEnvironmentSelection],
    ) -> Result<ResolvedStepSettings, String> {
        let (requirements, overrides, trusted_guardian_reviewer) = {
            let state = self.state.lock().await;
            let configuration = &state.session_configuration;
            let stack = &configuration.original_config_do_not_use.config_layer_stack;
            (
                stack.requirements().clone(),
                configuration.model_info_overrides.clone(),
                configuration.trusted_guardian_reviewer,
            )
        };
        let constraints = StepSettingsConstraints {
            requirements: &requirements,
            guardian_approval_enabled: self.features.enabled(Feature::GuardianApproval),
            trusted_guardian_reviewer,
            has_full_disk_write_access: any_environment_has_full_disk_write(
                turn_context,
                environments,
            ),
        };
        let settings = current
            .apply_update(
                update,
                &constraints,
                self.services.models_manager.as_ref(),
                &overrides,
                &self.features,
            )
            .await
            .map_err(|error| error.to_string())?;
        // Changes to the selected model or reviewer must also satisfy the
        // policy that continues to apply to this turn's MCP actions.
        if update.approvals_reviewer.is_some() || update.model.is_some() {
            let requirements = turn_context.config.config_layer_stack.requirements();
            requirements
                .approvals_reviewer
                .can_set(&settings.approvals_reviewer())
                .and_then(|()| {
                    settings.selected().validate(&StepSettingsConstraints {
                        requirements,
                        ..constraints
                    })
                })
                .map_err(|error| error.to_string())?;
        }
        Ok(settings)
    }

    /// Rechecks ordinary managed authorization after asynchronous resolution.
    /// Unlike the temporary legacy-turn check, these requirements also apply
    /// once all execution consumers read their captured `StepContext`.
    pub(super) fn validate_active_step_settings(
        &self,
        turn_context: &TurnContext,
        settings: &ResolvedStepSettings,
        configuration: &SessionConfiguration,
        environments: &[TurnEnvironmentSelection],
    ) -> ConstraintResult<()> {
        let requirements = configuration
            .original_config_do_not_use
            .config_layer_stack
            .requirements();
        settings.revalidate(&StepSettingsConstraints {
            requirements,
            guardian_approval_enabled: self.features.enabled(Feature::GuardianApproval),
            trusted_guardian_reviewer: configuration.trusted_guardian_reviewer,
            has_full_disk_write_access: any_environment_has_full_disk_write(
                turn_context,
                environments,
            ),
        })
    }
}

fn any_environment_has_full_disk_write(
    turn: &TurnContext,
    environments: &[TurnEnvironmentSelection],
) -> bool {
    let fallback = turn.config.permissions.permission_profile();
    let mut known = environments
        .iter()
        .filter_map(|environment| environment_has_full_disk_write(environment, fallback));
    match known.next() {
        Some(first) => first || known.any(|full_write| full_write),
        None => fallback
            .file_system_sandbox_policy()
            .has_full_disk_write_access(),
    }
}

#[cfg(test)]
#[path = "step_activation_tests.rs"]
mod tests;
