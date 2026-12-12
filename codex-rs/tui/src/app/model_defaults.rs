//! Apply session model choices and save defaults for new conversations.
//!
//! A successful config write can still be overridden. Report that distinction without
//! replacing the active task's explicit selection with launch-time configuration.

use super::App;
use super::model_welcome::launch::skipped_upgrade;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ThreadParamsMode;
use crate::app_server_session::ThreadSettingsOwner;
use crate::config_update::replace_config_value;
use crate::legacy_core::config::edit::ConfigEditsBuilder;
use crate::service_tier_resolution;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ConfigEdit;
use codex_app_server_protocol::WriteStatus;
use codex_config::ConfigLayerSource;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ReasoningEffort;
use color_eyre::eyre::Result;

pub(super) enum ModelSelectionScope {
    Session,
    CloudDefault,
}

impl App {
    pub(super) async fn apply_default_model_selection(
        &mut self,
        app_server: &mut AppServerSession,
        model: String,
        effort: Option<ReasoningEffort>,
    ) {
        if self
            .active_thread_model_setting_update_params(model.clone())
            .is_some_and(|params| params.permissions.is_some())
            && self.reject_pending_permission_change()
        {
            return;
        }
        let model_changed = self.chat_widget.current_model() != model
            || self.chat_widget.current_collaboration_mode().model() != model;
        if model_changed {
            self.chat_widget.set_model(&model);
            self.sync_active_thread_model_setting(app_server, model.clone(), /*effort*/ None)
                .await;
            self.sync_active_thread_service_tier_to_cached_session()
                .await;
        }
        self.on_update_reasoning_effort(effort.clone());
        self.sync_active_thread_reasoning_setting(app_server, effort.clone())
            .await;
        self.persist_default_model_selection(app_server.request_handle(), model, effort)
            .await;
    }

    pub(super) async fn persist_default_model_selection(
        &mut self,
        request_handle: AppServerRequestHandle,
        model: String,
        effort: Option<ReasoningEffort>,
    ) {
        self.request_follow_transcript();
        match self
            .persist_model_defaults(
                request_handle,
                crate::config_update::build_model_selection_edits(model.as_str(), effort.as_ref()),
                "default model and reasoning effort",
            )
            .await
        {
            Ok(()) => {
                let effort_label = effort
                    .as_ref()
                    .map(std::string::ToString::to_string)
                    .unwrap_or_else(|| "default".to_string());
                tracing::info!("Selected model: {model}, Selected effort: {effort_label}");
                let mut message = format!("Model changed to {model}");
                if let Some(label) = Self::reasoning_label_for(&model, effort.as_ref()) {
                    message.push(' ');
                    message.push_str(&label);
                }
                self.chat_widget.add_info_message(message, /*hint*/ None);
            }
            Err(err) => {
                let error = crate::config_update::format_config_error(&err);
                tracing::error!(error = %error, "failed to persist model selection");
                self.chat_widget
                    .add_error_message(format!("Failed to save default model: {error}"));
            }
        }
    }

    pub(super) fn has_model_flag(&self) -> bool {
        self.harness_overrides.model.is_some()
            || self.cli_kv_overrides.iter().any(|(key, _)| key == "model")
    }

    pub(super) async fn save_cloud_model_default(
        &mut self,
        model: &str,
        mut effort: Option<ReasoningEffort>,
    ) -> Result<Option<String>, &'static str> {
        // The active thread can have a different provider and effort than the device.
        let cwd = self
            .backend_preference_context
            .local_cwd
            .clone()
            .unwrap_or_else(|| self.config.cwd.to_path_buf());
        let layers = self
            .rebuild_config_for_cwd(cwd)
            .await
            .map_err(|_| "Could not reload your user config.")?
            .config_layer_stack;
        let persistent = |key: &str| {
            layers
                .layers_high_to_low()
                .filter(|layer| layer.name != ConfigLayerSource::SessionFlags)
                .find_map(|layer| layer.config.get(key)?.as_str())
        };
        let provider = persistent("model_provider").unwrap_or(OPENAI_PROVIDER_ID);
        let endpoint =
            persistent("openai_base_url").and_then(super::ChatWidget::custom_inference_endpoint);
        if provider != OPENAI_PROVIDER_ID || endpoint.is_some() {
            self.chat_widget.add_info_message(
                "Local uses a custom provider or endpoint. Kept its saved default.".into(),
                /*hint*/ None,
            );
            return Ok(None);
        }
        let ultra = effort == Some(ReasoningEffort::Ultra);
        if ultra {
            let previous = layers
                .effective_user_config()
                .and_then(|user| user.get("model_reasoning_effort")?.clone().try_into().ok());
            effort = self.default_reasoning_effort_for_conversation_model(model, previous.as_ref());
            if effort.is_none() {
                return Ok(None);
            }
        }
        let path = self.local_settings.user_config_path.as_path();
        let mut edits = ConfigEditsBuilder::for_config_path(path);
        if let Some(to) = skipped_upgrade(self.model_catalog.models(), model) {
            edits = edits.record_model_migration_seen(model, to);
        }
        edits
            .set_model(Some(model), effort.clone())
            .apply()
            .await
            .map_err(|_| "Check your user config and file permissions.")?;
        let overrides = |key: &str, saved: Option<&str>| {
            layers
                .layers_high_to_low()
                .take_while(|l| !matches!(l.name, ConfigLayerSource::User { .. }))
                .find_map(|l| l.config.get(key)?.as_str())
                .is_some_and(|value| Some(value) != saved)
        };
        let effort = effort.as_ref().map(ReasoningEffort::as_str);
        let suffix = effort.map(|e| format!(" {e}")).unwrap_or_default();
        let note = if ultra { " (ultra this session)" } else { "" };
        let mut message = format!("Saved {model}{suffix} as your default{note}.");
        if self.has_model_flag() {
            message.push_str(" Your model flag takes priority on /new.");
        } else if overrides("model", Some(model)) || overrides("model_reasoning_effort", effort) {
            message.push_str(" Local settings override it here.");
        }
        Ok(Some(message))
    }

    pub(super) async fn select_session_model(
        &mut self,
        app_server: &mut AppServerSession,
        model: String,
        effort: Option<ReasoningEffort>,
        service_tier: Option<String>,
        scope: ModelSelectionScope,
    ) {
        if app_server.thread_params_mode() == ThreadParamsMode::Cloud {
            let Some(thread_id) = self
                .active_thread_id()
                .filter(|id| Some(*id) == self.chat_widget.thread_id())
            else {
                self.chat_widget.add_error_message(
                    "Open the Cloud conversation before choosing a model.".into(),
                );
                return;
            };
            let preset = self.model_catalog.models().iter().find(|preset| {
                preset.model == model
                    && effort.as_ref().is_none_or(|effort| {
                        *effort == preset.default_reasoning_effort
                            || preset
                                .supported_reasoning_efforts
                                .iter()
                                .any(|preset| &preset.effort == effort)
                    })
                    && preset.model_specialty.as_deref() != Some(MODEL_SPECIALTY_CYBER)
            });
            let Some(preset) = preset.filter(|_| {
                service_tier.is_none() && model != crate::model_catalog::LUNA_RESERVE_MODEL
            }) else {
                self.chat_widget.add_error_message(
                    "Choose a supported Cloud model and effort at the current speed.".into(),
                );
                return;
            };
            let mut message =
                session_model_confirmation(&model, effort.as_ref(), service_tier.as_deref());
            match app_server.stage_cloud_model_selection(thread_id, preset, effort.clone()) {
                Ok(dropped_tier) => {
                    if matches!(scope, ModelSelectionScope::CloudDefault)
                        && !self.loader_overrides.ignore_user_config
                    {
                        match self.save_cloud_model_default(&model, effort).await {
                            Ok(Some(saved)) => message = saved,
                            Ok(None) => {}
                            Err(reason) => self.chat_widget.add_error_message(format!(
                                "Failed to save the default model. {reason}"
                            )),
                        }
                    }
                    self.chat_widget.sync_model_commands();
                    self.chat_widget.refresh_status_surfaces();
                    self.chat_widget.add_info_message(message, /*hint*/ None);
                    if let Some(tier) = dropped_tier {
                        let tier = if tier == "priority" { "fast" } else { &tier };
                        self.chat_widget.add_warning_message(format!(
                            "{model} does not support {tier} speed. Cleared the pending speed change."
                        ));
                    }
                }
                Err(()) => self.chat_widget.add_error_message(
                    "The Cloud account changed. Reopen the conversation before choosing a model."
                        .into(),
                ),
            }
            return;
        }
        let upgrade = false;
        if let Some(message) = self
            .apply_local_session_model(app_server, model, effort, service_tier, upgrade)
            .await
        {
            self.chat_widget.add_info_message(message, /*hint*/ None);
        }
    }

    /// The picker writes a receipt to history. The welcome confirms in place.
    pub(super) async fn apply_local_session_model(
        &mut self,
        app_server: &mut AppServerSession,
        model: String,
        effort: Option<ReasoningEffort>,
        service_tier: Option<String>,
        upgrade: bool,
    ) -> Option<String> {
        // Changing effort or speed for the effective model must preserve permissions.
        let model_changed = self.chat_widget.current_model() != model;
        let params = if model_changed {
            self.active_thread_model_setting_update_params(model.clone())
        } else {
            self.active_thread_reasoning_setting_update_params(effort.clone())
        };
        if let Some(mut params) = params {
            if params.permissions.is_some() && self.reject_pending_permission_change() {
                return None;
            }
            params.effort = effort.clone();
            params.collaboration_mode = Some(
                self.chat_widget
                    .effective_collaboration_mode()
                    .with_updates(
                        Some(model.clone()),
                        Some(effort.clone()),
                        /*developer_instructions*/ None,
                    ),
            );
            params.service_tier = match service_tier.as_ref() {
                Some(tier) => Some(Some(tier.clone())),
                None => service_tier_resolution::service_tier_update_for_core(
                    self.chat_widget.config_ref().service_tier.as_deref(),
                    self.local_settings.notices.fast_default_opt_out,
                    self.chat_widget.config_ref().features.get(),
                    &model,
                    self.model_catalog.models(),
                ),
            };
            if upgrade {
                // A restore can hide an unsupported paid tier. Pin Standard in that case.
                params.collaboration_mode = None;
                let standard = Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE);
                params.service_tier = params.service_tier.filter(|s| s.as_deref() == standard);
            }
            if !self.send_model_settings_update(app_server, params).await {
                if app_server.thread_settings_update_supported {
                    return None;
                }
                if app_server.thread_params_mode().settings_owner() == ThreadSettingsOwner::Server {
                    self.chat_widget.add_error_message(
                        "This cloud conversation does not support changing its model from the TUI."
                            .into(),
                    );
                    return None;
                }
                if service_tier
                    .as_deref()
                    .is_some_and(|tier| tier != SERVICE_TIER_DEFAULT_REQUEST_VALUE)
                    || upgrade
                {
                    self.chat_widget.add_error_message(
                        "Model selection requires an app server with thread/settings/update support."
                            .into(),
                    );
                    return None;
                }
            }
        }
        let in_plan_mode = self.chat_widget.effective_collaboration_mode().mode == ModeKind::Plan;
        let ultra = effort == Some(ReasoningEffort::Ultra);
        let clear_default_ultra = self
            .chat_widget
            .current_collaboration_mode()
            .reasoning_effort()
            == Some(ReasoningEffort::Ultra)
            && self.config.model_reasoning_effort != Some(ReasoningEffort::Ultra);
        let clear_plan_ultra = self.chat_widget.config_ref().plan_mode_reasoning_effort
            == Some(ReasoningEffort::Ultra)
            && self.config.plan_mode_reasoning_effort != Some(ReasoningEffort::Ultra);
        if model_changed {
            self.chat_widget.set_model(&model);
        }
        if !in_plan_mode
            || (self.chat_widget.current_collaboration_mode().model() == model
                && (ultra || clear_default_ultra))
        {
            let default_effort = if in_plan_mode && effort == Some(ReasoningEffort::Persistent) {
                self.config.model_reasoning_effort.clone()
            } else {
                effort.clone()
            };
            self.chat_widget.set_reasoning_effort(default_effort);
        }
        if in_plan_mode || ultra || clear_plan_ultra {
            let plan_effort = if !in_plan_mode && effort == Some(ReasoningEffort::Persistent) {
                self.config.plan_mode_reasoning_effort.clone()
            } else {
                effort.clone()
            };
            self.chat_widget.set_plan_mode_reasoning_effort(plan_effort);
        }
        if let Some(service_tier) = service_tier.as_ref() {
            self.chat_widget
                .set_service_tier(Some(service_tier.clone()));
        }
        self.sync_active_thread_service_tier_to_cached_session()
            .await;
        let message = session_model_confirmation(&model, effort.as_ref(), service_tier.as_deref());
        Some(message)
    }

    /// Saving an older model opts out atomically, even mid-refresh or through Ultra.
    fn opt_out_edit(&self, edits: &mut Vec<ConfigEdit>) -> Option<(String, String)> {
        let choice = edits.iter().find(|e| e.key_path == "model")?;
        let model = choice.value.as_str()?;
        let target = skipped_upgrade(self.chat_widget.model_catalog().models(), model)?;
        if !self.can_choose_launch_default(Some(model)) {
            return None;
        }
        let key = format!(r#"notice.model_migrations."{model}""#);
        let skipped = (model.to_owned(), target.to_owned());
        edits.push(replace_config_value(key, target.into()));
        Some(skipped)
    }

    pub(super) async fn persist_model_defaults(
        &mut self,
        request_handle: AppServerRequestHandle,
        mut edits: Vec<ConfigEdit>,
        setting: &str,
    ) -> Result<()> {
        let declined = self.opt_out_edit(&mut edits);
        let response = crate::config_update::write_config_batch(request_handle, edits).await?;
        let notices = &mut self.local_settings.notices;
        notices.model_migrations.extend(declined);
        if response.status == WriteStatus::OkOverridden {
            self.chat_widget.add_warning_message(format!(
                "Saved {setting}, but a higher-priority configuration layer overrides the saved value."
            ));
        }
        Ok(())
    }
}

fn session_model_confirmation(
    model: &str,
    effort: Option<&ReasoningEffort>,
    service_tier: Option<&str>,
) -> String {
    let mut message = format!("Model changed to {model}");
    if let Some(label) = App::reasoning_label_for(model, effort) {
        message.push(' ');
        message.push_str(&label);
    }
    if let Some(service_tier) = service_tier {
        message.push(' ');
        message.push_str(if service_tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE {
            "standard"
        } else if service_tier == ServiceTier::Fast.request_value() {
            "fast"
        } else {
            service_tier
        });
    }
    message.push_str(" for this session only");
    message
}
