//! State and startup handling for a single captured environment.

use std::sync::Arc;

use codex_exec_server::Environment;
use codex_exec_server::EnvironmentConnectionState;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelection;
use futures::FutureExt;

use super::PendingConfiguration;
use super::ResolvedEnvironment;
use super::StartingTurnEnvironment;
use super::TurnEnvironmentResolution;
use super::TurnEnvironmentResult;
use crate::session::turn_context::TurnEnvironment;
use crate::shell_snapshot::ShellSnapshot;

mod snapshot;
pub use snapshot::TurnEnvironmentSnapshot;

/// Model-visible status. An admitted environment stays selected during a transport outage.
#[derive(Clone, Copy, Debug, serde::Deserialize, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EnvironmentStatus {
    Starting,
    Available,
    Failed,
    Reconnecting,
    Offline,
}

impl EnvironmentStatus {
    pub(crate) fn attached(environment: &Environment) -> Self {
        match environment
            .subscribe_connection_state()
            .map(|state| *state.borrow())
        {
            None | Some(EnvironmentConnectionState::Connected) => Self::Available,
            Some(EnvironmentConnectionState::Recovering) => Self::Reconnecting,
            Some(EnvironmentConnectionState::Disconnected) => Self::Offline,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Available => "ready",
            Self::Failed => "failed",
            Self::Reconnecting => "reconnecting",
            Self::Offline => "offline",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum TurnEnvironmentState {
    Ready(TurnEnvironment),
    Starting(StartingTurnEnvironment),
    /// Unavailable for execution, but still selected when evaluating permissions.
    Failed {
        // Keep the input form so connection failure doesn't hide whether config comes from the thread.
        selection: TurnEnvironmentSelection,
        required_skills: Vec<String>,
        error: String,
    },
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ResolveEnvError {
    #[error("No execution environment is selected for this turn.")]
    NoSelection,
    #[error("environment_id is required when multiple environments are selected.")]
    TargetRequired,
    #[error("unknown turn environment id `{0}`")]
    NotSelected(String),
    #[error("Selected environment `{0}` is unavailable.")]
    Unavailable(String),
}

impl TurnEnvironmentState {
    pub(crate) fn selection(&self) -> &TurnEnvironmentSelection {
        match self {
            Self::Ready(environment) => &environment.selection,
            Self::Starting(environment) => &environment.selection,
            Self::Failed { selection, .. } => selection,
        }
    }

    fn from_resolution(
        starting: StartingTurnEnvironment,
        resolved: Option<TurnEnvironmentResult>,
    ) -> Self {
        let required_skills = starting.attachment.environment.required_skills().to_vec();
        if let EnvironmentConfigState::Failed(error) = &starting.selection.config {
            let error = error.clone();
            return Self::Failed {
                required_skills,
                selection: starting
                    .config_origin
                    .into_input_selection(starting.selection),
                error,
            };
        }
        match resolved {
            Some(Ok(environment)) => match environment.into_turn_environment(
                starting.selection.clone(),
                starting.config_origin,
                starting.attachment,
            ) {
                Ok(environment) => Self::Ready(environment),
                Err(error) => Self::Failed {
                    required_skills,
                    selection: starting
                        .config_origin
                        .into_input_selection(starting.selection),
                    error,
                },
            },
            Some(Err(err)) => {
                tracing::debug!(
                    environment_id = %starting.selection.environment_id,
                    "skipping failed turn environment: {err}"
                );
                Self::Failed {
                    required_skills,
                    selection: starting
                        .config_origin
                        .into_input_selection(starting.selection),
                    error: err.to_string(),
                }
            }
            None => Self::Starting(starting),
        }
    }

    /// A child can reuse the captured executor even while its configuration is pending.
    pub(super) fn executor_for_child(&self) -> Option<&Arc<Environment>> {
        match self {
            Self::Ready(env) => Some(&env.attachment.environment),
            Self::Starting(env) => Some(&env.attachment.environment),
            Self::Failed { .. } => None,
        }
    }

    /// Reuse completed startup without resolving a pending owner's configuration.
    pub(super) fn inherit_startup(
        self,
        requested: &TurnEnvironmentSelection,
        shell_snapshot: &ShellSnapshot,
    ) -> (
        Option<TurnEnvironmentResolution>,
        Option<PendingConfiguration>,
    ) {
        // A workspace override keeps the executor but needs its own startup.
        if !self.selection().has_same_workspace(requested) {
            return (None, None);
        }
        let wants_ready = matches!(
            requested.config,
            EnvironmentConfigState::Ready(_) | EnvironmentConfigState::FromThread
        );
        let rebuild = self
            .executor_for_child()
            .is_some_and(|executor| !executor.is_remote())
            && shell_snapshot.should_rebuild_inherited();
        let mut ready = match self {
            Self::Ready(env) if wants_ready => ResolvedEnvironment {
                shell: env.shell,
                user_home_dir: env.user_home_dir,
                executor_platform_os: env.executor_platform_os,
                temporary_directories: env.temporary_directories,
                shell_snapshot: env.shell_snapshot,
                shell_snapshot_builder: shell_snapshot.clone(),
                shell_snapshot_cache: Arc::default(),
                shell_snapshot_v2_supported: env.shell_snapshot_v2_supported,
                installed_config: None,
            },
            Self::Starting(starting)
                if wants_ready
                    && matches!(starting.selection.config, EnvironmentConfigState::Ready(_)) =>
            {
                let Some(Ok(mut ready)) = starting.resolution.now_or_never() else {
                    return (None, None);
                };
                ready.shell_snapshot_builder = shell_snapshot.clone();
                ready.shell_snapshot_cache = Arc::default();
                ready.installed_config = None;
                ready
            }
            Self::Starting(starting)
                if matches!(requested.config, EnvironmentConfigState::Pending) =>
            {
                return (None, starting.owner_configuration());
            }
            _ => return (None, None),
        };
        if rebuild {
            ready.shell_snapshot = futures::future::ready(None).boxed().shared();
            ready.shell_snapshot_v2_supported = false;
        }
        (
            Some(futures::future::ready(Ok(ready)).boxed().shared()),
            None,
        )
    }
}
