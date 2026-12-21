//! New-session configuration from server defaults and explicit launch settings.
//!
//! Build the replacement configuration without replacing the active task's settings.

use super::resume_preparation::BackendSettings;
use super::*;
use crate::app_server_session::ProviderModelFallback;
use crate::app_server_session::StartupLaunchChoices;
use crate::app_server_session::launch_value;
use crate::local_settings::LocalSettings;
use crate::model_catalog::ModelListWarning;
use crate::model_catalog::ProviderChange;
use codex_config::config_toml::is_reserved_model_provider_id;

pub(crate) fn has_launch_setting(
    config: &Config,
    cli_kv_overrides: &[(String, TomlValue)],
    key: &str,
) -> bool {
    // A remote server cannot resolve this invocation's explicitly selected local profile.
    // Only count the profile when it supplies the effective value; project settings can shadow it.
    cli_kv_overrides.iter().any(|(path, _)| path == key)
        || launch_value(&config.config_layer_stack, key).is_some()
}

pub(super) fn overlay_reasoning_summary(
    config: &mut Config,
    defaults: &codex_app_server_protocol::Config,
    cli_kv_overrides: &[(String, TomlValue)],
) {
    if !has_launch_setting(config, cli_kv_overrides, "model_reasoning_summary") {
        config.model_reasoning_summary = defaults.model_reasoning_summary;
    }
    overlay_model_providers(config, defaults);
}

pub(super) fn overlay_model_providers(
    config: &mut Config,
    defaults: &codex_app_server_protocol::Config,
) {
    // Compare picker saves against the server's connection, even for a built-in
    // provider with no model_providers entry. Leave the client's live route alone.
    let id = defaults
        .model_provider
        .as_deref()
        .unwrap_or(codex_model_provider_info::OPENAI_PROVIDER_ID);
    if is_reserved_model_provider_id(id)
        && config.model_providers.contains_key(id)
        && let Some(provider) = super::server_provider(defaults, id, &config.cwd)
    {
        config.model_providers.insert(id.to_owned(), provider);
    }
    let providers = defaults
        .additional
        .get("model_providers")
        .and_then(serde_json::Value::as_object);
    // An explicit OpenAI launch can override another server default.
    let openai = codex_model_provider_info::OPENAI_PROVIDER_ID;
    if id != openai
        && let Some(provider) = config.model_providers.get_mut(openai)
    {
        provider.model_catalog_url = providers
            .and_then(|providers| providers.get(openai))
            .and_then(|entry| entry.get("model_catalog_url"))
            .and_then(|url| serde_json::from_value(url.clone()).ok());
    }
    if let Some(providers) = providers {
        for (id, definition) in providers {
            if !is_reserved_model_provider_id(id)
                && let Ok(provider) = serde_json::from_value(definition.clone())
            {
                config.model_providers.insert(id.clone(), provider);
            }
        }
    }
}

pub(super) fn overlay_startup_defaults(
    config: &mut Config,
    defaults: &codex_app_server_protocol::Config,
    cli_kv_overrides: &[(String, TomlValue)],
    harness_overrides: &ConfigOverrides,
) {
    if harness_overrides.model.is_none() && !has_launch_setting(config, cli_kv_overrides, "model") {
        config.model = defaults.model.clone();
    }
    if !has_launch_setting(config, cli_kv_overrides, "model_reasoning_effort") {
        config.model_reasoning_effort = defaults.model_reasoning_effort.clone();
    }
    overlay_reasoning_summary(config, defaults, cli_kv_overrides);
    if harness_overrides.service_tier.is_none()
        && !has_launch_setting(config, cli_kv_overrides, "service_tier")
    {
        config.service_tier = defaults
            .service_tier
            .as_deref()
            .map(crate::service_tier_resolution::normalize_tier);
    }
    if !has_launch_setting(config, cli_kv_overrides, "daybreak") {
        config.daybreak_enabled = defaults
            .additional
            .get("daybreak")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    }
}

fn has_session_override(response: &crate::config_update::EffectiveConfig, key: &str) -> bool {
    response.layers.iter().flatten().any(|layer| {
        layer["disabledReason"].is_null()
            && layer["name"]["type"] == "sessionFlags"
            && layer["config"].get(key).is_some()
    })
}

fn fallback_defaults<'a>(
    server: &AppServerSession,
    choices: &StartupLaunchChoices,
    response: &'a crate::config_update::EffectiveConfig,
) -> Option<&'a codex_app_server_protocol::Config> {
    if choices.model.is_some()
        || server
            .managed_new_thread_defaults()
            .is_some_and(|d| d.model.is_some())
        || has_session_override(response, "model")
    {
        return None;
    }
    Some(&response.config)
}

/// A saved model can belong to an earlier provider, even on a fresh launch.
/// Only replace inherited settings when the destination can supply a default.
pub(super) fn resolve_new_chat_model(
    server: &AppServerSession,
    provider: &str,
    config: &mut Config,
    choices: &mut StartupLaunchChoices,
    response: &crate::config_update::EffectiveConfig,
) {
    let Some(defaults) = fallback_defaults(server, choices, response) else {
        choices.provider_warning = None;
        return;
    };
    if choices.effort.is_none() && has_session_override(response, "model_reasoning_effort") {
        choices.effort = response
            .config
            .model_reasoning_effort
            .as_ref()
            .map(|effort| serde_json::json!(effort));
    }
    if let Some(default) = server.provider_fallback(config, provider, defaults) {
        // Another client can change the default while model/list is in flight.
        choices.provider_fallback = Some(ProviderModelFallback {
            provider: provider.to_owned(),
            model: default.model.clone(),
        });
        config.model = Some(default.model.clone());
        choices.model.clone_from(&config.model);
        if choices.effort.is_none() {
            config.model_reasoning_effort = Some(default.default_reasoning_effort.clone());
            choices.effort = Some(serde_json::json!(default.default_reasoning_effort));
        }
    }
}

impl App {
    /// Stage the first action from destination settings. The directory-specific Config
    /// is still required for permissions and trust, but supplies no execution defaults.
    pub(super) fn new_session_defaults(
        &self,
        config: &mut Config,
        server: &AppServerSession,
        local_settings: &LocalSettings,
        response: Option<&crate::config_update::EffectiveConfig>,
    ) -> StartupLaunchChoices {
        let defaults = response.map(|d| &d.config);
        let mut choices = StartupLaunchChoices::from_launch(
            &self.cli_kv_overrides,
            &self.harness_overrides,
            &self.loader_overrides,
            &config.config_layer_stack,
        );
        if server.thread_params_mode() == crate::ThreadParamsMode::Cloud
            && self.loader_overrides.user_config_profile.is_some()
            && !self.has_model_flag()
        {
            // On a switch from Local, validate profile defaults against the Cloud catalog too.
            choices.model = None;
        }
        let managed = server.managed_new_thread_defaults();
        choices.apply_model_defaults(managed);
        choices.apply_tier_defaults(managed, defaults);
        let selected = |key| launch_value(&config.config_layer_stack, key);
        config.model = choices.model.clone().or_else(|| defaults?.model.clone());
        config.model_reasoning_effort = choices
            .effort
            .as_ref()
            .and_then(|effort| serde_json::from_value(effort.clone()).ok())
            .or_else(|| defaults?.model_reasoning_effort.clone());
        config.model_reasoning_summary = selected("model_reasoning_summary")
            .and_then(|value| value.clone().try_into().ok())
            .or_else(|| defaults?.model_reasoning_summary);
        config.model_verbosity = selected("model_verbosity")
            .and_then(|value| value.clone().try_into().ok())
            .or_else(|| defaults?.model_verbosity);
        config.plan_mode_reasoning_effort = selected("plan_mode_reasoning_effort")
            .and_then(|value| value.clone().try_into().ok())
            .or_else(|| {
                serde_json::from_value(
                    defaults?
                        .additional
                        .get("plan_mode_reasoning_effort")?
                        .clone(),
                )
                .ok()
            });
        config.developer_instructions = self
            .harness_overrides
            .developer_instructions
            .clone()
            .or_else(|| {
                selected("developer_instructions")?
                    .as_str()
                    .map(str::to_owned)
            })
            .or_else(|| defaults?.developer_instructions.clone());
        choices.server_defaults_unavailable = defaults.is_none();
        config.daybreak_enabled = selected("daybreak")
            .and_then(toml::Value::as_bool)
            .or_else(|| defaults?.additional.get("daybreak")?.as_bool())
            .unwrap_or(false);
        config.service_tier = choices.service_tier.clone().flatten();
        config.model_provider_id = server
            .explicit_model_provider(config)
            .or_else(|| defaults?.model_provider.clone())
            .unwrap_or_else(|| codex_model_provider_info::OPENAI_PROVIDER_ID.to_owned());
        if let Some(defaults) = defaults {
            overlay_model_providers(config, defaults);
        }
        self.stage_new_model(server, config, &mut choices, local_settings, response);
        choices
    }

    // Check before config/read so a save cannot finish during the read and make
    // an old response look like a switch from a different client.
    pub(super) fn ensure_provider_save_complete(&self, server: &AppServerSession) -> Result<()> {
        self.try_lock_provider_change(server).map(drop)
    }

    fn try_lock_provider_change(
        &self,
        server: &AppServerSession,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ProviderChange>>> {
        self.provider_writes
            .get(&server.backend_id())
            .map(|write| write.try_lock())
            .transpose()
            .map_err(|_| {
                color_eyre::eyre::eyre!(
                    "Saving the default provider. Try /new after the save finishes."
                )
            })
    }

    pub(super) async fn new_session_execution(
        &self,
        config: &mut Config,
        server: &AppServerSession,
        local_settings: &LocalSettings,
        response: Option<&crate::config_update::EffectiveConfig>,
    ) -> Result<StartupLaunchChoices> {
        let mut choices = self.new_session_defaults(config, server, local_settings, response);
        let initial = server.catalogs.bootstrap_provider.as_deref();
        let catalog_blocked = if let Some(mut change) = self.try_lock_provider_change(server)? {
            // Track the default for picker writes, independently of which catalogs are loaded.
            if response.is_some()
                && initial.is_some()
                && change
                    .selected_provider(initial)
                    .is_some_and(|id| id != config.model_provider_id)
                && server
                    .client_provider_override_for_new_chats(config)
                    .is_none()
            {
                change.select(config.model_provider_id.clone(), initial);
            }
            change.blocks_models(initial)
        } else {
            false
        };
        if !catalog_blocked && let Some(response) = response {
            let provider = config.model_provider_id.clone();
            choices.provider_warning = server
                .ensure_provider_models(config, fallback_defaults(server, &choices, response))
                .await
                .filter(|_| config.model.is_some());
            resolve_new_chat_model(server, &provider, config, &mut choices, response);
        }
        choices.persistent_available = !catalog_blocked
            && server.persistent_available_for_new_chat(
                config,
                &config.model_provider_id,
                config.model.as_deref(),
            )
            && !(self.model_catalog.backend == Some(server.backend_id())
                && (self.chat_widget.restrict_model_picker_to_luna_reserve()
                    || self.chat_widget.waiting_for_luna_reserve()));
        Ok(choices)
    }

    // Wait for attachment. A failed start or a speculative worktree launch must
    // not consume the first chat after a provider switch.
    pub(super) fn finish_model_discovery(&mut self, warning: Option<ModelListWarning>) {
        let catalog = self.chat_widget.model_catalog();
        let config = self.chat_widget.config_ref();
        let provider = &config.model_provider_id;
        let switched = if let Ok(mut change) = catalog.provider_write.try_lock()
            && let ProviderChange::Selected { id, first_chat, .. } = &mut *change
            && id == provider
        {
            std::mem::take(first_chat)
        } else {
            false
        };
        let Some(warning) = warning else {
            return;
        };
        let name = config
            .model_providers
            .get(provider)
            .map(|info| info.name.as_str())
            .unwrap_or(provider);
        let message = match warning {
            ModelListWarning::SourceChanged => {
                let restart = match &self.chat_widget.remote_connection {
                    Some(connection) if connection.is_managed_daemon => {
                        "Use /daemon → Restart background server to refresh /model."
                    }
                    Some(_) => "Restart the app server to refresh /model.",
                    None => "Restart Codex to refresh /model.",
                };
                format!("{name} settings changed. The model list may be out of date. {restart}")
            }
            ModelListWarning::Unavailable if switched => {
                let model = self.chat_widget.current_model();
                format!(
                    "Couldn't load models from {name}. Using your saved model, {model}. Try /model to refresh."
                )
            }
            ModelListWarning::Unavailable => return,
        };
        self.chat_widget
            .add_to_history(history_cell::new_visible_warning_event(message));
    }

    pub(super) fn stage_new_model(
        &self,
        server: &AppServerSession,
        config: &mut Config,
        choices: &mut StartupLaunchChoices,
        settings: &LocalSettings,
        response: Option<&crate::config_update::EffectiveConfig>,
    ) {
        let widget = &self.chat_widget;
        if self.harness_overrides.model.is_none()
            && !server.model_upgrades_blocked
            && response.is_some_and(super::ModelWelcome::can_promote)
            && server.thread_params_mode() == crate::ThreadParamsMode::Embedded
            && self.loader_overrides.user_config_profile.is_none()
            && server.backend_id() == self.selected_backend_id()
            && widget.has_chatgpt_account()
            && widget.config_ref().model_provider_id == config.model_provider_id
            && let Some(models) = widget.welcome_models()
        {
            use super::model_welcome::launch;
            launch::new_thread(config, choices, settings, models, widget.account_plan);
        }
    }

    pub(super) fn new_session_permission_selection(&self) -> Option<PermissionProfileSelection> {
        let overview = &self.threads.overview;
        let viewing = self.chat_widget.is_external_writer_view();
        let selected = if let Some(thread_id) = self.chat_widget.thread_id()
            && !viewing
        {
            if let Some(selection) = overview.requested_permission_profiles.get(&thread_id) {
                return Some(selection.clone());
            }
            overview.selected_permission_profiles.get(&thread_id)?
        } else {
            let profile = self.runtime_permission_profile_override.as_ref()?;
            if profile.turn_override != RuntimePermissionProfileTurnOverride::LegacySandbox {
                return None;
            }
            &profile.active_permission_profile.as_ref()?.id
        };
        // The viewed task's settings belong to its writer. Only carry our own explicit choices.
        if viewing {
            return Some(PermissionProfileSelection {
                profile_id: selected.clone(),
                approval_policy: self
                    .runtime_approval_policy_override
                    .map(RuntimeApprovalPolicyOverride::policy),
                approvals_reviewer: self.runtime_approvals_reviewer_override,
                display_label: selected.clone(),
            });
        }
        let source = self.chat_widget.config_ref();
        let active = source.permissions.active_permission_profile()?;
        (selected == &active.id).then(|| PermissionProfileSelection {
            profile_id: active.id.clone(),
            approval_policy: Some(source.permissions.approval_policy.value().into()),
            approvals_reviewer: Some(source.approvals_reviewer),
            display_label: active.id,
        })
    }

    pub(super) async fn load_new_session_config(
        &mut self,
        app_server: &AppServerSession,
    ) -> Result<(Config, LocalSettings, StartupLaunchChoices)> {
        let settings = self.backend_settings();
        let cwd = self.chat_widget.config_ref().cwd.to_path_buf();
        self.load_new_session_config_from(app_server, &settings, cwd, /*cloud_switch*/ None)
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("Only a Cloud switch can be canceled"))
    }

    pub(super) async fn load_new_session_config_from(
        &mut self,
        app_server: &AppServerSession,
        settings: &BackendSettings,
        cwd: PathBuf,
        cloud_switch: Option<&mut tui::Tui>,
    ) -> Result<Option<(Config, LocalSettings, StartupLaunchChoices)>> {
        self.ensure_provider_save_complete(app_server)?;
        let defaults_cwd = match app_server.thread_params_mode() {
            crate::app_server_session::ThreadParamsMode::Embedded => cwd.as_path(),
            crate::app_server_session::ThreadParamsMode::Remote
            | crate::app_server_session::ThreadParamsMode::Cloud => {
                app_server.remote_cwd_override().unwrap_or(Path::new("."))
            }
        };
        let refresh = self.rebuild_config_for_cwd_from(
            &settings.config,
            &settings.local_settings,
            &settings.target,
            cwd.clone(),
        );
        let load = async {
            let defaults = crate::config_update::read_effective_config_if_supported(
                app_server.request_handle(),
                defaults_cwd,
            )
            .await?;
            Ok::<_, color_eyre::eyre::Report>((defaults, refresh.await))
        };
        let Some((defaults, refreshed_config)) = if let Some(tui) = cloud_switch {
            let events = tui.event_stream();
            super::cloud_switch_wait::wait_for_cloud_switch(
                self,
                tui,
                load,
                events,
                super::cloud_switch_wait::ClipboardHandoff::ContinueEditing,
            )
            .await
        } else {
            load.await.map(Some)
        }?
        else {
            return Ok(None);
        };
        // Stage local preferences and permission carryover without changing the active task.
        let (mut config, local_settings) = match refreshed_config {
            Ok(config) => {
                let local_settings = settings
                    .local_settings
                    .reloaded(&config.config_layer_stack)?;
                (config, local_settings)
            }
            Err(err) => {
                tracing::warn!(%err, "failed to refresh local settings before a new thread");
                (settings.config.clone(), settings.local_settings.clone())
            }
        };
        let projectless = if let Some(defaults) = defaults.as_ref() {
            crate::projectless::apply_defaults(
                &mut config,
                &self.harness_overrides,
                app_server,
                &self.environment_manager,
                defaults,
            )
        } else {
            crate::projectless::AppliedDefaults::default()
        };
        let mut choices = self
            .new_session_execution(&mut config, app_server, &local_settings, defaults.as_ref())
            .await?;
        apply_new_session_permissions(&mut choices, projectless, &settings.runtime);
        Ok(Some((config, local_settings, choices)))
    }
}

pub(super) fn apply_new_session_permissions(
    choices: &mut StartupLaunchChoices,
    projectless: crate::projectless::AppliedDefaults,
    runtime: &super::resume_preparation::RuntimeOverrides,
) {
    use crate::app_server_session::StartupApprovalPolicy;
    use crate::app_server_session::StartupApprovalsReviewer;

    if let Some(RuntimeApprovalPolicyOverride::Explicit(policy)) = runtime.approval_policy {
        choices.approval_policy = StartupApprovalPolicy::Invocation(Some(policy));
    }
    if let Some(reviewer) = runtime.approvals_reviewer {
        choices.approvals_reviewer = StartupApprovalsReviewer::Invocation(Some(reviewer.into()));
    }
    choices.select_startup_permissions(/*preset*/ None, &projectless, /*bootstrap*/ None);
}
