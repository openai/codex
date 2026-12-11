//! Fresh-thread overrides come from invocation inputs and deliberate product choices.
//! Explicit profile launches retain their existing resolved-config path until server profile
//! selection is available for connected launches.

use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigOverrides;
use codex_app_server_protocol::ApprovalsReviewer;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ThreadStartParams;
use codex_config::LoaderOverrides;
use codex_protocol::protocol::AskForApproval as CoreAskForApproval;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub(crate) struct StartupLaunchChoices {
    pub(crate) server_defaults_unavailable: bool,
    pub(super) server_model_cleared: bool,
    pub(crate) service_tier: Option<Option<String>>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<serde_json::Value>,
    pub(crate) cloud_environment: Option<codex_app_server_client::EnvironmentSelection>,
    pub(crate) accepted_model_migration: bool,
    pub(crate) persistent_available: bool,
    pub(super) additional_dirs: Vec<std::path::PathBuf>,
    provider: Option<String>,
    selected_profile: bool,
    pub(super) approval_policy: StartupApprovalPolicy,
    pub(super) approvals_reviewer: StartupApprovalsReviewer,
}

#[derive(Clone, Default)]
pub(super) enum StartupApprovalPolicy {
    #[default]
    ResolvedConfig,
    Invocation(Option<AskForApproval>),
    ConfigOverride(HashMap<String, serde_json::Value>),
}

#[derive(Clone, Copy, Default)]
pub(super) enum StartupApprovalsReviewer {
    #[default]
    Config,
    Invocation(Option<ApprovalsReviewer>),
}

impl StartupLaunchChoices {
    pub(crate) fn from_launch(
        cli_overrides: &[(String, toml::Value)],
        harness_overrides: &ConfigOverrides,
        loader_overrides: &LoaderOverrides,
        layers: &codex_config::ConfigLayerStack,
    ) -> Self {
        let service_tier = harness_overrides
            .service_tier
            .clone()
            .or_else(|| super::launch_overrides::launch_tier(layers).map(Some));
        let model = harness_overrides.model.clone().or_else(|| {
            super::launch_value(layers, "model")?
                .as_str()
                .map(str::to_owned)
        });
        let effort = super::launch_value(layers, "model_reasoning_effort")
            .map(|value| serde_json::json!(value));
        let additional_dirs = harness_overrides.additional_writable_roots.clone();
        if loader_overrides.user_config_profile.is_some() {
            let mut choices = Self {
                additional_dirs,
                service_tier,
                model,
                effort,
                provider: harness_overrides.model_provider.clone(),
                selected_profile: true,
                ..Self::default()
            };
            choices.apply_configured_reviewer(layers, harness_overrides.approvals_reviewer);
            return choices;
        }
        let value = |key| {
            cli_overrides
                .iter()
                .rev()
                .find(|(path, _)| path == key)
                .map(|(_, value)| value)
        };
        let approval_policy = if let Some(policy) = harness_overrides.approval_policy {
            StartupApprovalPolicy::Invocation(Some(policy.into()))
        } else if let Some(value) =
            codex_config::build_cli_overrides_layer(cli_overrides).get("approval_policy")
        {
            if value.is_str()
                && let Ok(policy) = value.clone().try_into::<CoreAskForApproval>()
            {
                StartupApprovalPolicy::Invocation(Some(policy.into()))
            } else {
                // Preserve each original assignment boundary: parent assignments replace,
                // while dotted assignments merge with the server's CLI layer.
                let overrides = cli_overrides
                    .iter()
                    .filter_map(|(path, _)| {
                        let mut keys = path.split('.');
                        if keys.next()? != "approval_policy"
                            || cli_overrides.iter().any(|(parent, _)| {
                                path.strip_prefix(parent)
                                    .is_some_and(|suffix| suffix.starts_with('.'))
                            })
                        {
                            return None;
                        }
                        let value = keys.try_fold(value, |value, key| value.get(key))?;
                        Some((path.clone(), serde_json::json!(value)))
                    })
                    .collect();
                StartupApprovalPolicy::ConfigOverride(overrides)
            }
        } else {
            StartupApprovalPolicy::Invocation(None)
        };
        Self {
            additional_dirs,
            service_tier,
            model,
            effort,
            accepted_model_migration: false,
            persistent_available: false,
            provider: harness_overrides.model_provider.clone().or_else(|| {
                value("model_provider")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
            }),
            cloud_environment: None,
            selected_profile: false,
            server_defaults_unavailable: false,
            server_model_cleared: false,
            approval_policy,
            approvals_reviewer: StartupApprovalsReviewer::Invocation(
                harness_overrides
                    .approvals_reviewer
                    .or_else(|| value("approvals_reviewer")?.clone().try_into().ok())
                    .map(Into::into),
            ),
        }
    }

    /// A resolved fallback belongs to the local provider and permissions. Let the
    /// destination choose its own reviewer unless one was explicitly selected.
    pub(crate) fn apply_configured_reviewer(
        &mut self,
        layers: &codex_config::ConfigLayerStack,
        reviewer_override: Option<codex_protocol::config_types::ApprovalsReviewer>,
    ) {
        self.approvals_reviewer = if reviewer_override.is_some()
            || layers
                .layers_high_to_low()
                .any(|layer| layer.config.get("approvals_reviewer").is_some())
        {
            StartupApprovalsReviewer::Config
        } else {
            StartupApprovalsReviewer::Invocation(None)
        };
    }

    pub(crate) fn apply_model_defaults(
        &mut self,
        defaults: Option<&codex_app_server_protocol::NewThreadModelDefaults>,
    ) {
        if self.model.is_none()
            && self.effort.is_none()
            && let Some(defaults) = defaults
        {
            self.model.clone_from(&defaults.model);
            self.effort = defaults
                .model_reasoning_effort
                .as_ref()
                .map(|effort| serde_json::json!(effort));
        }
    }

    pub(crate) fn apply_tier_defaults(
        &mut self,
        managed: Option<&codex_app_server_protocol::NewThreadModelDefaults>,
        defaults: Option<&codex_app_server_protocol::Config>,
    ) {
        self.server_model_cleared = defaults.is_some_and(|defaults| defaults.model.is_none());
        if self.service_tier.is_none() {
            self.service_tier = managed
                .and_then(|d| d.service_tier.as_deref())
                .or_else(|| defaults?.service_tier.as_deref())
                .map(crate::service_tier_resolution::normalize_tier)
                .map(Some);
        }
    }

    pub(crate) fn select_startup_permissions(
        &mut self,
        preset: Option<&Config>,
        policy: Option<CoreAskForApproval>,
        allowed: Option<&[AskForApproval]>,
    ) {
        if let Some(preset) = preset {
            self.approval_policy = StartupApprovalPolicy::ResolvedConfig;
            // The server enforces managed policy, warns on fallback and retains the request
            // so it can restore the reviewer if that restriction lifts.
            let requested = preset
                .requested_approvals_reviewer
                .unwrap_or(preset.approvals_reviewer);
            self.approvals_reviewer = StartupApprovalsReviewer::Invocation(Some(requested.into()));
        } else if let StartupApprovalPolicy::Invocation(None) = self.approval_policy
            && let Some(policy) = policy.map(AskForApproval::from)
            && allowed.is_none_or(|allowed| allowed.contains(&policy))
        {
            self.approval_policy = StartupApprovalPolicy::Invocation(Some(policy));
        }
    }

    pub(super) fn configure(self, params: &mut ThreadStartParams) {
        if self.selected_profile {
            params.model_provider = self.provider.or(params.model_provider.take());
            return;
        }
        if let StartupApprovalPolicy::ConfigOverride(overrides) = self.approval_policy {
            params.config.get_or_insert_default().extend(overrides);
        }
        params.model_provider = self.provider;
    }
}
