//! Tracks direct launch permission choices separately from configuration defaults.
//! Omitted choices let app-server restore the destination task's saved settings.

use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigOverrides;
use codex_app_server_protocol::SandboxPolicy;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_config::ConfigLayerSource;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResumePermissions {
    pub approval_policy: bool,
    pub approvals_reviewer: bool,
    pub profile: bool,
    pub workspace_roots: bool,
    /// Require the server to confirm the initial --approve-for-me preset before accepting input.
    pub confirm_preset: bool,
}

impl ResumePermissions {
    pub(crate) fn from_overrides(config: &Config, overrides: &ConfigOverrides) -> Self {
        let has = |path: &str| {
            config.config_layer_stack.layers_high_to_low().any(|layer| {
                matches!(layer.name, ConfigLayerSource::SessionFlags)
                    && path
                        .split('.')
                        .try_fold(&layer.config, |value, key| value.get(key))
                        .is_some()
            })
        };
        Self {
            confirm_preset: false,
            approval_policy: overrides.approval_policy.is_some() || has("approval_policy"),
            approvals_reviewer: overrides.approvals_reviewer.is_some() || has("approvals_reviewer"),
            profile: overrides.sandbox_mode.is_some()
                || overrides.permission_profile.is_some()
                || overrides.default_permissions.is_some()
                || has("default_permissions")
                || has("sandbox_mode")
                || has("sandbox_workspace_write")
                || has("permissions")
                || has("network"),
            // A resume root list replaces every saved root. Neither --cd nor --add-dir
            // supplies that list.
            workspace_roots: overrides.workspace_roots.is_some()
                || has("sandbox_workspace_write.writable_roots"),
        }
    }

    pub(crate) const PRESET: Self = Self {
        confirm_preset: true,
        ..Self::CURRENT_CONFIG
    };

    pub(crate) const CURRENT_CONFIG: Self = Self {
        approval_policy: true,
        approvals_reviewer: true,
        profile: true,
        workspace_roots: true,
        confirm_preset: false,
    };
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ForkPermissions {
    pub approval_policy: Option<codex_protocol::protocol::AskForApproval>,
    pub approvals_reviewer: Option<codex_protocol::config_types::ApprovalsReviewer>,
    pub profile_id: Option<String>,
    pub workspace_write: Option<SandboxPolicy>,
}

impl ForkPermissions {
    pub(crate) fn from_overrides(
        config: &Config,
        overrides: &ConfigOverrides,
    ) -> color_eyre::Result<Self> {
        let layers = &config.config_layer_stack;
        let flag = |key: &str| crate::app_server_session::launch_value(layers, key);
        let direct = |key: &str| {
            layers.layers_high_to_low().any(|layer| {
                matches!(layer.name, ConfigLayerSource::SessionFlags)
                    && layer.config.get(key).is_some()
            })
        };
        let profile = layers
            .layers_high_to_low()
            .find_map(|layer| match &layer.name {
                ConfigLayerSource::User {
                    profile: Some(_), ..
                } => Some(&layer.config),
                _ => None,
            });
        let from_profile = |key: &str| profile.is_some_and(|values| values.get(key).is_some());
        let supplied = |key: &str| direct(key) || from_profile(key);
        if overrides.permission_profile.is_some()
            || overrides.workspace_roots.is_some()
            || !overrides.additional_writable_roots.is_empty()
            || (supplied("sandbox_workspace_write")
                && overrides.sandbox_mode != Some(SandboxMode::ReadOnly))
            || supplied("network")
            || (supplied("permissions") && flag("permissions").is_none())
        {
            color_eyre::eyre::bail!(
                "Cannot verify custom rules or additional directories when forking a saved thread."
            );
        }
        // Follow the selector precedence in resolve_permission_config. A direct named
        // choice wins across layers. Otherwise only the highest selector is relevant.
        let selector = layers.layers_high_to_low().find_map(|layer| {
            ["default_permissions", "sandbox_mode"]
                .into_iter()
                .find(|key| layer.config.get(*key).is_some())
        });
        let named = overrides.default_permissions.as_deref().or_else(|| {
            if direct("default_permissions") || selector == Some("default_permissions") {
                return flag("default_permissions")?.as_str();
            }
            None
        });
        let sandbox = overrides.sandbox_mode.or_else(|| {
            if named.is_some() || selector != Some("sandbox_mode") {
                return None;
            }
            flag("sandbox_mode")?.clone().try_into().ok()
        });
        // A managed fallback must not turn an explicit choice into a different grant.
        let profile_id = match sandbox {
            Some(SandboxMode::ReadOnly) => Some(BUILT_IN_PERMISSION_PROFILE_READ_ONLY),
            Some(SandboxMode::WorkspaceWrite) => Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE),
            Some(SandboxMode::DangerFullAccess) => {
                Some(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS)
            }
            None => named,
        };
        let profile_changed = match (profile_id, config.permissions.active_permission_profile()) {
            (Some(id), Some(active)) => active.id != id,
            (Some(_), None) => sandbox.is_none_or(|mode| {
                codex_config::sandbox_mode_requirement_for_permission_profile(
                    config.permissions.permission_profile(),
                ) != mode.into()
            }),
            (None, _) => supplied("default_permissions") || supplied("sandbox_mode"),
        };
        // A dotted approval flag can supply only part of a granular policy.
        let approval_policy = match overrides.approval_policy {
            None if flag("approval_policy").is_some() => Some(
                layers.effective_config()["approval_policy"]
                    .clone()
                    .try_into()?,
            ),
            policy => policy,
        };
        let approvals_reviewer = overrides.approvals_reviewer.or(flag("approvals_reviewer")
            .cloned()
            .map(toml::Value::try_into)
            .transpose()?);
        if profile_changed
            || (approval_policy.is_none() && supplied("approval_policy"))
            || (approvals_reviewer.is_none() && supplied("approvals_reviewer"))
            || approval_policy
                .is_some_and(|policy| policy != config.permissions.approval_policy.value())
            || approvals_reviewer.is_some_and(|reviewer| reviewer != config.approvals_reviewer)
        {
            color_eyre::eyre::bail!(
                "The requested fork permissions are overridden by managed settings."
            );
        }
        // The fork response cannot confirm managed path denials or network rules.
        let explicit =
            profile_id.is_some() || approval_policy.is_some() || approvals_reviewer.is_some();
        let custom = profile_id.is_some_and(|id| !id.starts_with(':'));
        let requirements = layers.requirements();
        let denied_reads = requirements
            .filesystem
            .as_ref()
            .is_some_and(|fs| !fs.value.deny_read.is_empty());
        let network = requirements.network.is_some()
            && (profile_id != Some(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS)
                || config.managed_network_requirements_enabled());
        if (explicit && (denied_reads || network)) || (custom && from_profile("permissions")) {
            color_eyre::eyre::bail!("Cannot verify local permission rules when forking.");
        }
        if flag("permissions").is_some() && !custom {
            color_eyre::eyre::bail!("Select the custom permission profile to use when forking.");
        }
        let workspace_write = if sandbox == Some(SandboxMode::WorkspaceWrite) {
            let mut policy: SandboxPolicy = config
                .permissions
                .permission_profile()
                .to_legacy_sandbox_policy(config.cwd.as_path())?
                .into();
            if let SandboxPolicy::WorkspaceWrite { writable_roots, .. } = &mut policy {
                writable_roots.clear();
            }
            Some(policy)
        } else {
            None
        };
        let profile_id = profile_id.map(str::to_owned);
        Ok(Self {
            approval_policy,
            approvals_reviewer,
            profile_id: profile_id.filter(|_| workspace_write.is_none()),
            workspace_write,
        })
    }
}

/// The daemon may have rejoined an already-loaded thread and ignored the resume overrides.
pub(crate) fn initial_resume_update(
    config: &Config,
    response: &ThreadResumeResponse,
) -> color_eyre::Result<Option<ThreadSettingsUpdateParams>> {
    // Workspace Write implicitly grants cwd. A named profile also preserves
    // the thread's runtime roots, so it cannot supply missing ones.
    let profile = config.permissions.active_permission_profile();
    let requested: HashSet<_> = config
        .workspace_roots
        .iter()
        .map(codex_utils_absolute_path::AbsolutePathBuf::as_path)
        .collect();
    let active: HashSet<_> = response
        .runtime_workspace_roots
        .iter()
        .map(codex_utils_path_uri::LegacyAppPathString::as_path)
        .collect();
    if response.cwd.as_path() != config.cwd.as_path()
        || !active.is_subset(&requested)
        || (profile.is_some() && active != requested)
    {
        color_eyre::eyre::bail!("Cannot apply --approve-for-me to a different workspace.");
    }
    let approval_policy = config.permissions.approval_policy.value().into();
    let approvals_reviewer = config.approvals_reviewer.into();
    let mut settings = ThreadSettingsUpdateParams {
        thread_id: response.thread.id.clone(),
        approval_policy: Some(approval_policy),
        approvals_reviewer: Some(approvals_reviewer),
        ..Default::default()
    };
    let sandbox: SandboxPolicy = config
        .permissions
        .effective_permission_profile()
        .to_legacy_sandbox_policy(config.cwd.as_path())?
        .into();
    let sandbox_changed = sorted_roots(response.sandbox.clone()) != sorted_roots(sandbox.clone());
    if let Some(profile) = profile {
        if sandbox_changed
            || response
                .active_permission_profile
                .as_ref()
                .is_none_or(|active| active.id != profile.id)
        {
            settings.permissions = Some(profile.id);
        }
    } else if sandbox_changed {
        settings.sandbox_policy = Some(sandbox);
    }
    if response.approval_policy == approval_policy
        && response.approvals_reviewer == approvals_reviewer
        && settings.permissions.is_none()
        && settings.sandbox_policy.is_none()
    {
        return Ok(None);
    }
    Ok(Some(settings))
}

fn sorted_roots(mut policy: SandboxPolicy) -> SandboxPolicy {
    if let SandboxPolicy::WorkspaceWrite { writable_roots, .. } = &mut policy {
        writable_roots.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    }
    policy
}

#[cfg(test)]
#[path = "resume_permissions_tests.rs"]
mod tests;
