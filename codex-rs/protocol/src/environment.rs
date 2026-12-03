//! Environment requests, thread selections, and attachment authority.
//! Selections bind requests to the thread's capability roots before runtime use.

use crate::capabilities::EnvironmentCapabilityRoots;
use crate::capabilities::SelectedCapabilityRoot;
use crate::config_types::PluginsDefaultConfig;
use crate::config_types::ShellEnvironmentPolicy;
use crate::config_types::WindowsSandboxLevel;
use crate::mcp_policy::EnvironmentMcpPolicy;
use crate::models::PermissionProfile;
use crate::models::PermissionProfileSnapshot;
use crate::protocol::AskForApproval;
use crate::sandbox::SandboxType;
use codex_execpolicy_rules::RequirementsExecPolicy;
use codex_network_policy_types::EnvironmentNetworkPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

/// An environment requested by a caller, before attaching the receiving thread's roots.
///
/// Callers choose the environment and paths, but startup may still need to load roots from
/// saved history or inherited attachments. Keeping this input separate lets the receiving
/// thread construct a complete selection instead of filling in missing roots later.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnvironmentRequest {
    pub environment_id: String,
    pub cwd: PathUri,
    pub workspace_roots: Vec<PathUri>,
    pub config: EnvironmentConfigState,
}

/// An environment selected for a thread, with its capability roots already attached.
///
/// Runtime snapshots carry this value so capability discovery uses the roots captured
/// with the environment. Construct it from a request and the receiving thread's roots.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnvironmentSelection {
    pub environment_id: String,
    pub cwd: PathUri,
    pub workspace_roots: Vec<PathUri>,
    pub config: EnvironmentConfigState,
    /// Roots selected by the client for this environment when the thread started.
    pub selected_capability_roots: EnvironmentCapabilityRoots,
}

impl TurnEnvironmentSelection {
    /// Capture requests in ID order so equality, startup, and discovery ignore caller order.
    pub fn select_all(
        requests: Vec<TurnEnvironmentRequest>,
        roots: &[SelectedCapabilityRoot],
    ) -> Vec<Self> {
        let mut selections: Vec<_> = requests
            .into_iter()
            .map(|request| Self::new(request, roots))
            .collect();
        selections.sort_by(|a, b| a.environment_id.cmp(&b.environment_id));
        selections
    }

    /// Attaches this environment's roots before the selection enters runtime state.
    /// The caller supplies the receiving thread's roots so reselection restores them and
    /// reusing an environment from another thread does not reuse that thread's root choices.
    pub fn new(request: TurnEnvironmentRequest, roots: &[SelectedCapabilityRoot]) -> Self {
        Self {
            selected_capability_roots: EnvironmentCapabilityRoots::for_environment(
                &request.environment_id,
                roots,
            ),
            environment_id: request.environment_id,
            cwd: request.cwd,
            workspace_roots: request.workspace_roots,
            config: request.config,
        }
    }

    /// Whether these selections refer to the same environment and workspace.
    /// Unlike full selection equality, this ignores configuration and capability roots:
    /// those can differ between threads that follow the same owner's configuration.
    pub fn has_same_workspace(&self, other: &Self) -> bool {
        self.environment_id == other.environment_id
            && self.cwd == other.cwd
            && self.workspace_roots == other.workspace_roots
    }

    /// Requests this environment again; the receiving thread supplies its own roots.
    /// This explicit conversion discards thread-owned state. Test inputs should instead
    /// construct requests directly so they do not depend on runtime selection fields.
    pub fn into_request(self) -> TurnEnvironmentRequest {
        TurnEnvironmentRequest {
            environment_id: self.environment_id,
            cwd: self.cwd,
            workspace_roots: self.workspace_roots,
            config: self.config,
        }
    }
}

/// The environments captured by a thread and its fallback working directory.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnvironmentSelections {
    pub legacy_fallback_cwd: AbsolutePathBuf,
    pub environments: Vec<TurnEnvironmentSelection>,
}

impl TurnEnvironmentSelections {
    pub fn new(
        legacy_fallback_cwd: AbsolutePathBuf,
        environments: Vec<TurnEnvironmentSelection>,
    ) -> Self {
        Self {
            legacy_fallback_cwd,
            environments,
        }
    }

    /// Requests these environments again, leaving root choices to the receiving thread.
    pub fn into_requests(self) -> TurnEnvironmentRequests {
        TurnEnvironmentRequests {
            legacy_fallback_cwd: self.legacy_fallback_cwd,
            environment_requests: self
                .environments
                .into_iter()
                .map(TurnEnvironmentSelection::into_request)
                .collect(),
        }
    }
}

/// Environment input supplied together with its fallback working directory.
/// The receiving thread attaches roots in `select` before capturing these environments.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnvironmentRequests {
    pub legacy_fallback_cwd: AbsolutePathBuf,
    pub environment_requests: Vec<TurnEnvironmentRequest>,
}

impl TurnEnvironmentRequests {
    pub fn new(
        legacy_fallback_cwd: AbsolutePathBuf,
        environment_requests: Vec<TurnEnvironmentRequest>,
    ) -> Self {
        Self {
            legacy_fallback_cwd,
            environment_requests,
        }
    }

    /// Constructs selections with the receiving thread's roots, including roots retained
    /// while an environment was deselected. Snapshots can then carry complete selections.
    pub fn select(self, roots: &[SelectedCapabilityRoot]) -> TurnEnvironmentSelections {
        TurnEnvironmentSelections {
            legacy_fallback_cwd: self.legacy_fallback_cwd,
            environments: TurnEnvironmentSelection::select_all(self.environment_requests, roots),
        }
    }
}

/// Configuration supplied for a thread's selected environment.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum EnvironmentConfigState {
    /// Preserve the existing thread-derived environment configuration.
    FromThread,
    /// The owner will supply environment configuration later.
    Pending,
    /// The owner supplied configuration for this environment attachment.
    Ready(EnvironmentConfig),
    /// The owner could not supply configuration for this environment attachment.
    Failed(String),
}

/// Full Access requires no approvals and unrestricted permissions everywhere selected.
/// Thread-owned attachments inherit the fallback profile; unresolved owner authority
/// is never Full Access. All approval and background-review paths use this decision.
pub fn has_full_access<'a>(
    approval_policy: AskForApproval,
    thread_profile: &PermissionProfile,
    environments: impl IntoIterator<Item = &'a EnvironmentConfigState>,
) -> bool {
    let mut environments = environments.into_iter().peekable();
    approval_policy == AskForApproval::Never
        && if environments.peek().is_none() {
            matches!(thread_profile, PermissionProfile::Disabled)
        } else {
            environments.all(|environment| match environment {
                EnvironmentConfigState::FromThread => {
                    matches!(thread_profile, PermissionProfile::Disabled)
                }
                EnvironmentConfigState::Ready(config) => {
                    matches!(
                        config.permission_profile.permission_profile(),
                        PermissionProfile::Disabled
                    )
                }
                EnvironmentConfigState::Pending | EnvironmentConfigState::Failed(_) => false,
            })
        }
}

/// Activation preferences for installations on one executor.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct EnvironmentPluginsConfig {
    #[serde(default, rename = "_default", skip_serializing_if = "Option::is_none")]
    pub default: Option<PluginsDefaultConfig>,
    #[serde(default, flatten)]
    pub plugins: BTreeMap<String, EnvironmentPluginConfig>,
    /// Rejected entries on this attachment. Thread preferences cannot enable these installations.
    #[serde(skip)]
    pub invalid_plugin_ids: BTreeSet<String>,
}

/// Naming a plugin lists this installation. An omitted flag inherits the default.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentPluginConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

/// Resolved configuration for a thread/environment attachment.
#[derive(Clone, PartialEq)]
pub struct EnvironmentConfig {
    /// Hooks from this environment's effective managed requirements.
    pub environment_hooks: crate::hooks::HookEventsToml,
    /// Whether shell tools may start login shells in this environment.
    pub allow_login_shell: bool,
    /// Effective workspace roots resolved for this environment attachment.
    pub workspace_roots: Vec<PathUri>,
    /// Resolved permissions for this thread's environment attachment.
    pub permission_profile: PermissionProfileSnapshot,
    /// Controls which environment variables shell commands may inherit.
    pub shell_environment_policy: ShellEnvironmentPolicy,
    /// Legacy Windows restricted-token setup level for this environment attachment.
    pub windows_sandbox_level: WindowsSandboxLevel,
    /// Concrete Windows sandbox backend selected for this environment attachment.
    pub windows_sandbox_type: SandboxType,
    /// Whether this environment requests legacy Landlock mode.
    pub use_legacy_landlock: bool,
    /// Additional managed command restrictions for this environment attachment.
    pub exec_policy: Option<RequirementsExecPolicy>,
    /// Executor-local activation preferences. Thread settings take precedence.
    pub plugins: EnvironmentPluginsConfig,
    /// Additional managed MCP restrictions for this environment attachment.
    pub mcp_policy: Option<EnvironmentMcpPolicy>,
    /// Owner-provided traffic restrictions. `None` keeps the existing controller policy.
    pub network_policy: Option<EnvironmentNetworkPolicy>,
    /// Capability roots selected for this thread's environment attachment.
    pub selected_capability_roots: Vec<SelectedCapabilityRoot>,
}

impl std::fmt::Debug for EnvironmentConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EnvironmentConfig")
            .field("environment_hooks", &self.environment_hooks.handler_count())
            .field("allow_login_shell", &self.allow_login_shell)
            .field("workspace_roots", &self.workspace_roots)
            .field("permission_profile", &self.permission_profile)
            .field("shell_environment_policy", &"<redacted>")
            .field("windows_sandbox_level", &self.windows_sandbox_level)
            .field("windows_sandbox_type", &self.windows_sandbox_type)
            .field("use_legacy_landlock", &self.use_legacy_landlock)
            .field("exec_policy", &self.exec_policy)
            .field("plugins", &self.plugins.plugins.len())
            .field("mcp_policy", &self.mcp_policy)
            .field("network_policy", &self.network_policy)
            .field("selected_capability_roots", &self.selected_capability_roots)
            .finish()
    }
}
