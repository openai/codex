//! Service-tier selection and model-catalog helpers for `ChatWidget`.

use super::ChatWidget;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_server_session::ThreadSettingsOwner;
use crate::bottom_pane::slash_commands::ServiceTierCommand;
use crate::service_tier_resolution;
use crate::status::StatusAccountDisplay;
use codex_features::Feature;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelServiceTier;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::SPEED_TIER_FAST;

impl ChatWidget {
    pub(crate) fn set_service_tier(&mut self, service_tier: Option<String>) {
        self.config.service_tier = service_tier;
        self.refresh_effective_service_tier();
        self.refresh_model_dependent_surfaces();
    }

    pub(crate) fn current_service_tier(&self) -> Option<&str> {
        self.effective_service_tier.as_deref()
    }

    pub(crate) fn configured_service_tier(&self) -> Option<String> {
        self.config.service_tier.clone()
    }

    pub(crate) fn service_tier_update_for_core(&self) -> Option<Option<String>> {
        service_tier_resolution::service_tier_update_for_core(
            self.config.service_tier.as_deref(),
            self.local_settings.notices.fast_default_opt_out,
            self.config.features.get(),
            self.current_model(),
            &self.model_catalog.try_list_models().unwrap_or_default(),
        )
    }

    pub(super) fn fast_mode_enabled(&self) -> bool {
        self.config.features.enabled(Feature::FastMode)
    }

    pub(crate) fn can_toggle_fast_mode_from_keybinding(&self) -> bool {
        self.fast_mode_enabled()
            && self.current_model_fast_service_tier().is_some()
            && !self.is_user_turn_pending_or_running()
            && self.bottom_pane.no_modal_or_popup_active()
    }

    pub(crate) fn toggle_fast_mode_from_ui(&mut self) {
        let Some(fast_tier) = self.current_model_fast_service_tier() else {
            return;
        };
        self.toggle_service_tier_from_ui(fast_tier);
    }

    pub(crate) fn toggle_service_tier_from_ui(&mut self, command: ServiceTierCommand) {
        if self.thread_params_mode.settings_owner() == ThreadSettingsOwner::Server {
            if let Some(thread_id) = self.thread_id {
                self.app_event_tx.send(AppEvent::ToggleCloudServiceTier {
                    thread_id,
                    tier: command.id,
                });
            } else {
                self.add_error_message(
                    "Open the Cloud conversation before choosing a speed.".into(),
                );
            }
            return;
        }
        let next_tier = if self.current_service_tier() == Some(command.id.as_str()) {
            Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string())
        } else {
            Some(command.id)
        };
        self.set_service_tier_selection(next_tier);
    }

    pub(super) fn model_speed_tiers<'a>(
        &'a self,
        model: &'a ModelPreset,
    ) -> impl Iterator<Item = &'a ModelServiceTier> {
        model
            .service_tiers
            .iter()
            .filter(|tier| self.config.features.service_tier_enabled(&tier.id))
    }

    // The OpenAI API can accept explicit Flex requests even when the bundled
    // catalog omits Flex. Keep suggestions limited to advertised speeds.
    pub(super) fn allows_unadvertised_speed(&self, speed: &str) -> bool {
        speed == ServiceTier::Flex.request_value()
            && self.config.model_provider_id == OPENAI_PROVIDER_ID
            && self.status_account_display == Some(StatusAccountDisplay::ApiKey)
    }

    pub(crate) fn sync_model_commands(&mut self) {
        self.bottom_pane
            .set_persistent_command_description(self.persistent_command_description());
        self.refresh_goal_status_indicator_for_time_tick();
        let commands = self.current_model_service_tier_commands();
        self.bottom_pane
            .set_service_tier_commands_enabled(!commands.is_empty());
        let mut speeds = crate::slash_command_settings::ModelSpeeds::new();
        let (selected_model, effort) = self.selected_model_and_effort();
        // All selection paths, including shortcuts and staged Cloud choices, refresh here.
        if let Some(effort) = effort
            && effort != ReasoningEffort::Persistent
        {
            self.effort_before_persistent
                .insert(self.persistent_effort_mode(), effort);
        }
        for model in self.model_catalog.models() {
            let tiers: Vec<_> = self
                .model_speed_tiers(model)
                .map(|tier| tier.id.clone())
                .collect();
            if model.model == selected_model {
                speeds.insert(None, tiers.clone());
            }
            if model.show_in_picker {
                speeds.insert(Some(model.model.clone()), tiers);
            }
        }
        let description = (!selected_model.is_empty()).then(|| {
            let model = self.model_display_name_for(&selected_model);
            format!("{model} · choose model and reasoning effort")
        });
        self.bottom_pane
            .set_model_commands(description, commands, speeds);
    }

    pub(crate) fn current_model_service_tier_commands(&self) -> Vec<ServiceTierCommand> {
        let (model, _) = self.selected_model_and_effort();
        self.model_catalog
            .models()
            .iter()
            .find(|preset| preset.model == model)
            .into_iter()
            .flat_map(|preset| self.model_speed_tiers(preset))
            .map(|tier| ServiceTierCommand {
                id: tier.id.clone(),
                name: tier.name.to_lowercase(),
                description: tier.description.clone(),
            })
            .collect()
    }

    fn set_service_tier_selection(&mut self, service_tier: Option<String>) {
        self.set_service_tier(service_tier.clone());
        self.app_event_tx
            .send(AppEvent::CodexOp(AppCommand::override_turn_context(
                /*cwd*/ None,
                /*approval_policy*/ None,
                /*approvals_reviewer*/ None,
                /*permission_profile*/ None,
                /*active_permission_profile*/ None,
                /*model*/ None,
                /*effort*/ None,
                /*summary*/ None,
                Some(service_tier.clone()),
                /*collaboration_mode*/ None,
            )));
        self.app_event_tx
            .send(AppEvent::PersistServiceTierSelection { service_tier });
    }

    fn current_model_fast_service_tier(&self) -> Option<ServiceTierCommand> {
        self.current_model_service_tier_commands()
            .into_iter()
            .find(|tier| tier.name.eq_ignore_ascii_case(SPEED_TIER_FAST))
    }

    pub(super) fn accepted_model(&self) -> &str {
        self.cloud_picker_selection.as_ref().map_or_else(
            || self.current_model(),
            |selection| selection.model.as_str(),
        )
    }

    // Cloud stages one selection per thread, shared across collaboration modes.
    pub(super) fn persistent_effort_mode(&self) -> super::ModeKind {
        if self.thread_params_mode == crate::ThreadParamsMode::Cloud {
            super::ModeKind::Default
        } else {
            self.active_mode_kind()
        }
    }

    pub(super) fn selected_model_and_effort(&self) -> (String, Option<ReasoningEffort>) {
        self.thread_id
            .and_then(|id| self.pending_cloud_turn_settings.as_ref()?.model(id))
            .map_or_else(
                || {
                    (
                        self.accepted_model().to_owned(),
                        self.accepted_reasoning_effort(),
                    )
                },
                |selection| (selection.model, selection.effort),
            )
    }

    pub(crate) fn selected_model(&self) -> String {
        self.selected_model_and_effort().0
    }

    pub(super) fn refresh_effective_service_tier(&mut self) {
        if self.thread_params_mode.settings_owner() == ThreadSettingsOwner::Server {
            self.effective_service_tier
                .clone_from(&self.config.service_tier);
            return;
        }
        self.effective_service_tier = self.service_tier_for(self.current_model());
    }

    pub(crate) fn service_tier_for(&self, model: &str) -> Option<String> {
        service_tier_resolution::effective_service_tier(
            self.config.service_tier.as_deref(),
            self.local_settings.notices.fast_default_opt_out,
            self.config.features.get(),
            model,
            self.model_catalog.models(),
        )
    }
}
