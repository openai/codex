//! New-session configuration from server defaults and explicit launch settings.
//!
//! Build the replacement configuration without replacing the active task's settings.

use super::resume_preparation::BackendSettings;
use super::*;
use crate::app_server_session::StartupLaunchChoices;
use crate::app_server_session::launch_value;
use crate::local_settings::LocalSettings;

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
    if let Some(providers) = defaults
        .additional
        .get("model_providers")
        .and_then(serde_json::Value::as_object)
    {
        let built_in =
            codex_model_provider_info::built_in_model_providers(/*openai_base_url*/ None);
        for (id, definition) in providers {
            if !built_in.contains_key(id)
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

impl App {
    /// Stage the first action from destination settings. The directory-specific Config
    /// is still required for permissions and trust, but supplies no execution defaults.
    pub(super) fn new_session_execution(
        &self,
        config: &mut Config,
        server: &AppServerSession,
        defaults: Option<&codex_app_server_protocol::Config>,
    ) -> StartupLaunchChoices {
        let mut choices = StartupLaunchChoices::from_launch(
            &self.cli_kv_overrides,
            &self.harness_overrides,
            &self.loader_overrides,
            &config.config_layer_stack,
        );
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
        choices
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
        mut cloud_switch: Option<&mut tui::Tui>,
    ) -> Result<Option<(Config, LocalSettings, StartupLaunchChoices)>> {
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
        let Some((defaults, refreshed_config)) = if let Some(tui) = cloud_switch.as_deref_mut() {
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
        if let Some(defaults) = defaults.as_ref() {
            // A local fallback must not override a reviewer configured on the remote host.
            if app_server.thread_params_mode() == crate::ThreadParamsMode::Remote
                && let Some(reviewer) = defaults.config.approvals_reviewer
                && self.harness_overrides.approvals_reviewer.is_none()
                && !config
                    .config_layer_stack
                    .layers_high_to_low()
                    .any(|layer| layer.config.get("approvals_reviewer").is_some())
            {
                config.approvals_reviewer = reviewer.to_core();
            }
            crate::projectless::apply_defaults(
                &mut config,
                &self.harness_overrides,
                app_server,
                &self.environment_manager,
                defaults,
            );
        }
        if let Err(error) = self.apply_runtime_policy_overrides_with_reviewer(
            &mut config,
            RuntimePolicyOverrideScope::ExplicitOnly,
            settings.config.approvals_reviewer,
        ) {
            if let Some(tui) = cloud_switch {
                let events = tui.event_stream();
                if super::cloud_switch_wait::finish_failed_cloud_switch(self, tui, events)
                    .await
                    .is_break()
                {
                    return Ok(None);
                }
            }
            return Err(error);
        }
        let choices = self.new_session_execution(
            &mut config,
            app_server,
            defaults.as_ref().map(|d| &d.config),
        );
        Ok(Some((config, local_settings, choices)))
    }
}
