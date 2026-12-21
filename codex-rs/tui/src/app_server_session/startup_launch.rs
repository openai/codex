//! Fresh-thread overrides come from invocation inputs and deliberate product choices.
//! A configuration profile can select a model or provider. The executing server owns its permissions.

use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigOverrides;
use codex_app_server_protocol::ApprovalsReviewer;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::SandboxMode;
use codex_app_server_protocol::ThreadStartParams;
use codex_config::LoaderOverrides;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub(crate) struct StartupLaunchChoices {
    pub(crate) server_defaults_unavailable: bool,
    pub(super) server_model_cleared: bool,
    pub(crate) provider_fallback: Option<ProviderModelFallback>,
    pub(crate) provider_warning: Option<crate::model_catalog::ModelListWarning>,
    pub(crate) service_tier: Option<Option<String>>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<serde_json::Value>,
    pub(crate) cloud_environment: Option<codex_app_server_client::EnvironmentSelection>,
    pub(crate) accepted_model_migration: bool,
    pub(crate) persistent_available: bool,
    pub(super) additional_dirs: Vec<std::path::PathBuf>,
    pub(super) permission_flags: HashMap<String, serde_json::Value>,
    provider: Option<String>,
    selected_profile: bool,
    pub(super) sandbox: StartupSandbox,
    pub(crate) approval_policy: StartupApprovalPolicy,
    pub(crate) approvals_reviewer: StartupApprovalsReviewer,
}

/// Keep the replacement paired with the provider that advertised it.
#[derive(Clone)]
pub(crate) struct ProviderModelFallback {
    pub(crate) provider: String,
    pub(crate) model: String,
}

impl ProviderModelFallback {
    pub(crate) fn confirmed(self, session: &super::ThreadSessionState) -> Option<Self> {
        (self.provider == session.model_provider_id && self.model == session.model).then_some(self)
    }
}

#[derive(Clone, Default)]
pub(super) enum StartupSandbox {
    #[default]
    Server,
    Mode(SandboxMode),
    Profile(String),
    ResolvedConfig,
}

#[derive(Clone, Default)]
pub(crate) enum StartupApprovalPolicy {
    #[default]
    ResolvedConfig,
    Invocation(Option<AskForApproval>),
    /// Check the server allowlist only if a later picker selection hasn't superseded this default.
    Projectless(AskForApproval),
    ConfigOverride(HashMap<String, serde_json::Value>),
}

#[derive(Clone, Copy, Default)]
pub(crate) enum StartupApprovalsReviewer {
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
        let permission_flags = cli_overrides
            .iter()
            .filter(|(key, _)| {
                matches!(
                    key.as_str(),
                    "default_permissions" | "sandbox_mode" | "approvals_reviewer"
                )
            })
            .map(|(key, value)| (key.clone(), serde_json::json!(value)))
            .collect();
        let sandbox = match (
            harness_overrides.sandbox_mode,
            &harness_overrides.default_permissions,
        ) {
            (Some(mode), _) => StartupSandbox::Mode(mode.into()),
            (_, Some(name)) => StartupSandbox::Profile(name.clone()),
            _ if harness_overrides.permission_profile.is_some() => StartupSandbox::ResolvedConfig,
            _ => StartupSandbox::Server,
        };
        let selected_profile = loader_overrides.user_config_profile.is_some();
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
                    .filter(|_| !selected_profile)
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
            }),
            cloud_environment: None,
            selected_profile,
            permission_flags,
            sandbox,
            server_defaults_unavailable: false,
            server_model_cleared: false,
            provider_fallback: None,
            provider_warning: None,
            approval_policy,
            approvals_reviewer: StartupApprovalsReviewer::Invocation(
                harness_overrides.approvals_reviewer.map(Into::into),
            ),
        }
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
        projectless: &crate::projectless::AppliedDefaults,
        bootstrap: Option<&super::AppServerBootstrap>,
    ) {
        if let Some(preset) = preset {
            self.sandbox = StartupSandbox::ResolvedConfig;
            self.approval_policy = StartupApprovalPolicy::ResolvedConfig;
            // The server enforces managed policy, warns on fallback and retains the request
            // so it can restore the reviewer if that restriction lifts.
            let requested = preset
                .requested_approvals_reviewer
                .unwrap_or(preset.approvals_reviewer);
            self.approvals_reviewer = StartupApprovalsReviewer::Invocation(Some(requested.into()));
            return;
        }
        if projectless.workspace_write {
            self.sandbox = StartupSandbox::Profile(
                codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string(),
            );
        }
        if let StartupApprovalPolicy::Invocation(None) = self.approval_policy
            && let Some(policy) = projectless.approval_policy.map(AskForApproval::from)
        {
            let Some(bootstrap) = bootstrap else {
                self.approval_policy = StartupApprovalPolicy::Projectless(policy);
                return;
            };
            let allowed = bootstrap.allowed_approval_policies.as_deref();
            if allowed.is_none_or(|allowed| allowed.contains(&policy)) {
                self.approval_policy = StartupApprovalPolicy::Invocation(Some(policy));
            }
        }
    }

    pub(crate) fn apply_permission_selection(
        &mut self,
        selection: &super::PermissionProfileSelection,
    ) {
        self.sandbox = StartupSandbox::Profile(selection.profile_id.clone());
        self.approval_policy = StartupApprovalPolicy::Invocation(selection.approval_policy);
        self.approvals_reviewer =
            StartupApprovalsReviewer::Invocation(selection.approvals_reviewer.map(Into::into));
    }

    pub(super) fn configure(&self, params: &mut ThreadStartParams) {
        if self.provider.is_some() || !self.selected_profile {
            params.model_provider.clone_from(&self.provider);
        }
    }

    pub(super) fn apply_provider_fallback(&self, params: &mut ThreadStartParams) {
        if let Some(fallback) = &self.provider_fallback {
            params.model_provider = Some(fallback.provider.clone());
        }
    }
}
