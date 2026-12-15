//! Canonical TUI session state shared across app-server routing, chat display, and status UI.
//!
//! The app-server API is the boundary for session lifecycle events. Once those responses enter
//! TUI, this module holds the small internal state shape used by app orchestration and widgets.

use std::path::PathBuf;
use std::sync::Arc;

use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ThreadEnvironment;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionNetworkProxyRuntime {
    pub(crate) http_addr: String,
    pub(crate) socks_addr: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MessageHistoryMetadata {
    pub(crate) log_id: u64,
    pub(crate) entry_count: usize,
}

/// Display-only snapshot of the server's legacy sandbox projection and approval settings.
/// A profile name does not imply that we know the profile's full definition.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConfirmedPermissions {
    /// The legacy projection cannot verify that a directory fork preserves read denials.
    pub(crate) block_directory_fork: bool,
    pub(crate) profile: PermissionProfile,
    pub(crate) active: Option<ActivePermissionProfile>,
    pub(crate) policy: AskForApproval,
    pub(crate) reviewer: codex_protocol::config_types::ApprovalsReviewer,
    pub(crate) cwd: PathUri,
    pub(crate) roots: Vec<PathUri>,
}

impl ConfirmedPermissions {
    pub(crate) fn approval_label(&self) -> String {
        if self.policy == AskForApproval::OnRequest {
            return match self.reviewer {
                ApprovalsReviewer::AutoReview => "Approve for me".into(),
                ApprovalsReviewer::User => "Ask for approval".into(),
            };
        }
        self.policy.to_core().to_string()
    }

    pub(crate) fn from_update(
        settings: &codex_app_server_protocol::ThreadSettings,
        profile: &PermissionProfile,
        cwd: &PathUri,
        previous: Option<&Self>,
    ) -> Arc<Self> {
        // TODO(anp): Track confirmed permissions and workspace roots per environment.
        let roots = match settings.environments.as_deref() {
            Some(envs) => envs
                .iter()
                .find(|env| {
                    envs.len() == 1 || env.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID
                })
                .and_then(|env| {
                    crate::app_server_session::decode_workspace_roots(
                        &env.runtime_workspace_roots,
                        env.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID,
                    )
                    .ok()
                })
                .unwrap_or_default(),
            None => previous
                .filter(|snapshot| &snapshot.cwd == cwd)
                .map(|snapshot| snapshot.roots.clone())
                .unwrap_or_default(),
        };
        Arc::new(Self {
            // Core preserves read denials across in-thread profile changes.
            block_directory_fork: previous.is_some_and(|p| p.block_directory_fork),
            profile: profile.clone(),
            active: settings.active_permission_profile.clone().map(Into::into),
            policy: settings.approval_policy,
            reviewer: settings.approvals_reviewer.to_core(),
            cwd: cwd.clone(),
            roots,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ThreadSessionState {
    /// This TUI opened saved history without a live attachment.
    pub(crate) read_only_history: bool,
    /// Inferred child sessions can carry settings copied from the primary thread.
    pub(crate) thread_settings_confirmed: bool,
    pub(crate) daybreak_enabled: bool,
    pub(crate) windows_sandbox_host: crate::app::WindowsSandboxHost,
    pub(crate) thread_id: ThreadId,
    pub(crate) forked_from_id: Option<ThreadId>,
    pub(crate) fork_parent_title: Option<String>,
    pub(crate) thread_name: Option<String>,
    pub(crate) model: String,
    pub(crate) model_provider_id: String,
    pub(crate) service_tier: Option<String>,
    /// Only server responses and notifications populate this. The execution fields below
    /// may include local overrides or defaults borrowed from another thread.
    pub(crate) confirmed_permissions: Option<Arc<ConfirmedPermissions>>,
    pub(crate) approval_policy: AskForApproval,
    pub(crate) approvals_reviewer: codex_protocol::config_types::ApprovalsReviewer,
    /// Permission snapshot used to restore widget configuration. Legacy app-server
    /// responses are converted to a profile at ingestion time using the
    /// response cwd so cached sessions do not reinterpret cwd-bound grants.
    /// Turn requests must not treat this snapshot as a local permission
    /// override unless the user explicitly changed permissions in the TUI.
    pub(crate) permission_profile: PermissionProfile,
    /// Named or implicit built-in profile that produced `permission_profile`,
    /// when the server knows it.
    pub(crate) active_permission_profile: Option<ActivePermissionProfile>,
    pub(crate) cwd: PathUri,
    /// Native cwd of the sole selected executor, which can differ from the app-server cwd.
    // TODO(anp): Track each workspace so the sidebar and status line can show its environment.
    pub(crate) default_environment_cwd: Option<EnvironmentCwd>,
    pub(crate) runtime_workspace_roots: Vec<PathUri>,
    pub(crate) instruction_source_paths: Vec<PathUri>,
    pub(crate) reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    pub(crate) collaboration_mode: Option<Box<CollaborationMode>>,
    pub(crate) message_history: Option<MessageHistoryMetadata>,
    pub(crate) network_proxy: Option<SessionNetworkProxyRuntime>,
    pub(crate) rollout_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EnvironmentCwd {
    pub(crate) path: LegacyAppPathString,
    pub(crate) is_server_local: bool,
    pub(crate) cwd_is_only_root: bool,
}

pub(crate) fn default_environment_cwd(
    environments: &[ThreadEnvironment],
) -> Option<EnvironmentCwd> {
    let [only] = environments else {
        return None;
    };
    Some(EnvironmentCwd {
        path: only.cwd.clone(),
        cwd_is_only_root: only.runtime_workspace_roots == std::slice::from_ref(&only.cwd),
        is_server_local: only.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID,
    })
}

impl ThreadSessionState {
    pub(crate) fn set_fork_parent(&mut self, parent: Option<&str>) {
        let parent = parent.and_then(|id| ThreadId::from_string(id).ok());
        // The cached title belongs to the old parent. Drop it if the parent changes or is absent.
        if self.forked_from_id != parent {
            self.fork_parent_title = None;
        }
        self.forked_from_id = parent;
    }

    pub(crate) fn set_cwd_retargeting_implicit_runtime_workspace_root(&mut self, cwd: PathUri) {
        let previous_cwd = std::mem::replace(&mut self.cwd, cwd);
        retarget_workspace_root(&mut self.runtime_workspace_roots, &previous_cwd, &self.cwd);
    }
}

/// Sync the native portion of the server's root list into both host-local config views.
pub(crate) fn sync_local_workspace_roots(
    config: &mut crate::legacy_core::config::Config,
    roots: &[PathUri],
) {
    config.workspace_roots = roots
        .iter()
        .filter_map(|root| root.to_abs_path().ok())
        .collect();
    config
        .permissions
        .set_workspace_roots(config.workspace_roots.clone());
}

/// Retarget an implicit cwd root while preserving other roots and their order.
pub(crate) fn retarget_workspace_root(
    roots: &mut Vec<PathUri>,
    previous_cwd: &PathUri,
    cwd: &PathUri,
) {
    if !roots.contains(previous_cwd) {
        return;
    }
    let previous_roots = std::mem::take(roots);
    roots.push(cwd.clone());
    for root in previous_roots {
        if &root != previous_cwd && !roots.contains(&root) {
            roots.push(root);
        }
    }
}

/// Local config materializes native workspace roots itself. Resolve foreign roots before storing
/// the display profile so permissions for those workspaces survive that host-local step.
pub(crate) fn display_profile_for_roots(
    profile: PermissionProfile,
    roots: &[PathUri],
) -> PermissionProfile {
    if roots.iter().any(|root| root.to_abs_path().is_err()) {
        profile.materialize_project_roots_with_path_uris(roots)
    } else {
        profile
    }
}
