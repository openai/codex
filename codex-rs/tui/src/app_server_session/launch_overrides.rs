//! Project winning invocation and profile choices before building thread request overrides.
//! Other layers can shadow launch choices but must never supply request defaults.

use super::ThreadParamsMode;
use super::web_search;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_features::Features;

use std::collections::HashMap;

pub(super) fn is_launch_source(source: &ConfigLayerSource) -> bool {
    matches!(
        source,
        ConfigLayerSource::SessionFlags
            | ConfigLayerSource::User {
                profile: Some(_),
                ..
            }
    )
}

pub(crate) fn launch_value<'a>(layers: &'a ConfigLayerStack, key: &str) -> Option<&'a toml::Value> {
    let layer = layers
        .layers_high_to_low()
        .find(|layer| layer.config.get(key).is_some())?;
    is_launch_source(&layer.name).then(|| &layer.config[key])
}

pub(crate) struct LaunchOverrides {
    pub(super) service_tier: Option<Option<String>>,
    pub(super) model: Option<String>,
    pub(super) effort: Option<serde_json::Value>,
    overrides: HashMap<String, serde_json::Value>,
}

impl LaunchOverrides {
    pub(super) fn capture(
        layers: &ConfigLayerStack,
        features: &Features,
        thread_params_mode: ThreadParamsMode,
        bypass_hook_trust: bool,
    ) -> Self {
        let mut session_config = toml::Value::Table(toml::Table::new());
        for layer in layers.layers_low_to_high() {
            if matches!(&layer.name, ConfigLayerSource::SessionFlags) {
                codex_config::merge_toml_values(&mut session_config, &layer.config);
            }
        }
        let mut overrides: HashMap<_, _> = session_config
            .as_table()
            .into_iter()
            .flatten()
            .filter(|(key, _)| {
                matches!(
                    key.as_str(),
                    "allow_login_shell"
                        | "default_permissions"
                        | "features"
                        | "network"
                        | "permissions"
                        | "personality"
                        | "sandbox_workspace_write"
                        | "shell_environment_policy"
                        | "suppress_unstable_features_warning"
                )
            })
            .filter_map(|(key, value)| {
                serde_json::to_value(value)
                    .ok()
                    .map(|value| (key.clone(), value))
            })
            .collect();
        // Only winning launch choices may replace server defaults or saved thread settings.
        let origins = layers.origins();
        let effective = layers.effective_config();
        web_search::apply_launch_override(
            features,
            thread_params_mode,
            &effective,
            &origins,
            &mut overrides,
        );
        let is_launch = |key: &str| {
            origins
                .get(key)
                .is_some_and(|origin| is_launch_source(&origin.name))
        };
        for key in ["model_reasoning_summary", "model_verbosity"] {
            if is_launch(key) {
                overrides.insert(key.to_string(), serde_json::json!(effective[key]));
            }
        }
        if is_launch("features.concurrent_reasoning_summaries") {
            overrides
                .entry("features".to_string())
                .or_insert_with(|| serde_json::json!({}))["concurrent_reasoning_summaries"] =
                serde_json::json!(effective["features"]["concurrent_reasoning_summaries"]);
        }
        if bypass_hook_trust {
            overrides.insert("bypass_hook_trust".into(), true.into());
        }
        Self {
            service_tier: None,
            model: None,
            effort: None,
            overrides,
        }
    }

    // Only fresh threads opt out. Resuming or forking must preserve existing goals.
    pub(super) fn disable_goals(&mut self) {
        // A new features table would replace unrelated server-side feature overrides.
        if let Some(features) = self.overrides.get_mut("features") {
            features["goals"] = false.into();
        } else {
            self.overrides.insert("features.goals".into(), false.into());
        }
    }

    pub(super) fn into_request(mut self) -> Option<HashMap<String, serde_json::Value>> {
        if let Some(effort) = self.effort {
            self.overrides
                .insert("model_reasoning_effort".into(), effort);
        }
        (!self.overrides.is_empty()).then_some(self.overrides)
    }

    pub(super) fn for_launch(
        layers: &ConfigLayerStack,
        features: &Features,
        mode: ThreadParamsMode,
        bypass_hook_trust: bool,
        choices: &super::StartupLaunchChoices,
    ) -> Self {
        let mut launch = Self::capture(layers, features, mode, bypass_hook_trust);
        // Keep path-bearing rules from the normalized session layer. Selector flags
        // come from the invocation. The server resolves precedence with managed settings.
        launch.overrides.remove("default_permissions");
        launch.overrides.extend(choices.permission_flags.clone());
        if !matches!(choices.sandbox, super::StartupSandbox::Server) {
            launch.overrides.remove("default_permissions");
            launch.overrides.remove("sandbox_mode");
        }
        if !matches!(
            choices.approvals_reviewer,
            super::StartupApprovalsReviewer::Invocation(None)
        ) {
            launch.overrides.remove("approvals_reviewer");
        }
        if let super::StartupApprovalPolicy::ConfigOverride(policy) = &choices.approval_policy {
            launch.overrides.extend(policy.clone());
        }
        Self {
            model: choices.model.clone(),
            effort: choices.effort.clone(),
            service_tier: choices.service_tier.clone(),
            ..launch
        }
    }

    // Lifecycle adapter for directory-specific launch layers and deliberate session settings.
    // Fresh starts and cold resumes select model and effort independently before serialization.
    pub(crate) fn for_session(
        config: &crate::legacy_core::config::Config,
        mode: ThreadParamsMode,
    ) -> Self {
        let mut launch = Self::capture(
            &config.config_layer_stack,
            config.features.get(),
            mode,
            config.bypass_hook_trust,
        );
        launch.service_tier = config.service_tier.clone().map(Some);
        if mode.settings_owner() == super::ThreadSettingsOwner::Client {
            launch.model = config.model.clone();
        }
        launch.effort = config
            .model_reasoning_effort
            .as_ref()
            .map(|effort| serde_json::json!(effort));
        launch
    }
}

pub(crate) fn launch_tier(layers: &ConfigLayerStack) -> Option<String> {
    launch_value(layers, "service_tier")?
        .as_str()
        .map(crate::service_tier_resolution::normalize_tier)
}
