//! Operations on a captured environment. Only this module and its snapshot
//! implementation can inspect the lifecycle variants.

use std::sync::Arc;

use codex_environment_id::EnvironmentNames;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentConnectionState;
use codex_protocol::capabilities::EnvironmentCapabilityRoots;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_utils_output_truncation::ErrorContextBudget;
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

/// Where the model learns about readiness for this step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EnvironmentStatusMode {
    #[default]
    Inline,
    OnUse,
}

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

/// One environment captured for a turn. The selection stays bound to the same
/// executor even if the live registry replaces or removes it.
#[derive(Clone, Debug)]
pub(crate) struct TurnEnvironmentState {
    lifecycle: Lifecycle,
}

/// Startup and connection status are independent. A ready executor can go offline.
#[derive(Clone, Debug)]
enum Lifecycle {
    Ready(TurnEnvironment),
    Starting(StartingTurnEnvironment),
    /// Unavailable for execution, but still selected when evaluating permissions.
    Failed {
        // Keep the input form so connection failure doesn't hide whether config comes from the thread.
        selection: TurnEnvironmentSelection,
        // A native worker can keep this target selected on its captured handle.
        captured: Option<Arc<StartingTurnEnvironment>>,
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
    #[error("Environment `{0}` is starting.")]
    Starting(String),
    #[error("Environment `{environment_id}` failed to start: {reason}")]
    Failed {
        environment_id: String,
        reason: String,
    },
    #[error("Selected environment `{0}` is unavailable.")]
    Unavailable(String),
}

impl ResolveEnvError {
    /// A detached terminal may reference an executor this step cannot name.
    pub(crate) fn for_model(self, names: &EnvironmentNames) -> Self {
        if !names.is_assigned() {
            return self;
        }
        match self {
            Self::NotSelected(id) => names
                .display(&id)
                .map_or(Self::NoSelection, Self::NotSelected),
            Self::Starting(id) => names.display(&id).map_or(Self::NoSelection, Self::Starting),
            Self::Failed {
                environment_id,
                reason,
            } => names
                .display(&environment_id)
                .map_or(Self::NoSelection, |environment_id| Self::Failed {
                    environment_id,
                    reason,
                }),
            Self::Unavailable(id) => names
                .display(&id)
                .map_or(Self::NoSelection, Self::Unavailable),
            Self::NoSelection | Self::TargetRequired => self,
        }
    }
}

impl TurnEnvironmentState {
    fn ready(environment: TurnEnvironment) -> Self {
        Self {
            lifecycle: Lifecycle::Ready(environment),
        }
    }

    fn starting(environment: StartingTurnEnvironment) -> Self {
        Self {
            lifecycle: Lifecycle::Starting(environment),
        }
    }

    /// The original selection remains available during startup and after failure.
    pub(crate) fn selection(&self) -> &TurnEnvironmentSelection {
        match &self.lifecycle {
            Lifecycle::Ready(environment) => &environment.selection,
            Lifecycle::Starting(environment) => &environment.selection,
            Lifecycle::Failed { selection, .. } => selection,
        }
    }

    /// Inspect known executor metadata without waiting or reconnecting.
    pub(crate) fn resolved(&self) -> Option<&TurnEnvironment> {
        match &self.lifecycle {
            Lifecycle::Ready(env) => Some(env),
            Lifecycle::Starting(_) | Lifecycle::Failed { .. } => None,
        }
    }

    /// Report startup progress and failure details when the prompt omits readiness.
    pub(crate) fn for_execution(
        &self,
        mode: EnvironmentStatusMode,
    ) -> Result<&TurnEnvironment, ResolveEnvError> {
        let id = || self.selection().environment_id.clone();
        match &self.lifecycle {
            Lifecycle::Ready(environment) => Ok(environment),
            Lifecycle::Starting(_) if mode == EnvironmentStatusMode::OnUse => {
                Err(ResolveEnvError::Starting(id()))
            }
            Lifecycle::Failed { error, .. } if mode == EnvironmentStatusMode::OnUse => {
                Err(ResolveEnvError::Failed {
                    environment_id: id(),
                    reason: ErrorContextBudget::default().take(error).to_owned(),
                })
            }
            Lifecycle::Starting(_) | Lifecycle::Failed { .. } => {
                Err(ResolveEnvError::Unavailable(id()))
            }
        }
    }

    /// Report startup progress or the current connection status of a resolved executor.
    pub(crate) fn readiness(&self) -> Result<EnvironmentStatus, &str> {
        match &self.lifecycle {
            Lifecycle::Ready(env) => Ok(EnvironmentStatus::attached(env.environment())),
            Lifecycle::Starting(_) => Ok(EnvironmentStatus::Starting),
            Lifecycle::Failed { error, .. } => Err(error),
        }
    }

    /// Wait for startup to finish, then report the current connection status.
    pub(crate) async fn wait_for_readiness(&self) -> Result<EnvironmentStatus, String> {
        if let Lifecycle::Starting(env) = &self.lifecycle {
            let env = env.wait_until_ready().await.map_err(|e| e.to_string())?;
            return Ok(EnvironmentStatus::attached(env));
        }
        self.readiness().map_err(str::to_owned)
    }

    fn from_resolution(
        starting: StartingTurnEnvironment,
        resolved: Option<TurnEnvironmentResult>,
    ) -> Self {
        let failed = |starting: StartingTurnEnvironment, error| Lifecycle::Failed {
            selection: starting.input_selection(),
            captured: Some(Arc::new(starting)),
            error,
        };
        if let EnvironmentConfigState::Failed(error) = &starting.selection.config {
            let error = error.clone();
            return Self {
                lifecycle: failed(starting, error),
            };
        }
        let lifecycle = match resolved {
            Some(Ok(environment)) => match environment.into_turn_environment(
                starting.selection.clone(),
                starting.config_origin,
                Arc::clone(&starting.attachment),
            ) {
                Ok(mut environment) => {
                    environment.inherited_offline = starting.inherited_offline;
                    Lifecycle::Ready(environment)
                }
                Err(error) => failed(starting, error),
            },
            Some(Err(err)) => {
                tracing::debug!(
                    environment_id = %starting.selection.environment_id,
                    "skipping failed turn environment: {err}"
                );
                failed(starting, err.to_string())
            }
            None => Lifecycle::Starting(starting),
        };
        Self { lifecycle }
    }

    pub(crate) fn inherited_offline(&self) -> bool {
        if let Some(ready) = self.resolved() {
            return ready.inherited_offline;
        }
        self.startup().is_some_and(|s| s.inherited_offline)
    }

    fn startup(&self) -> Option<&StartingTurnEnvironment> {
        match &self.lifecycle {
            Lifecycle::Starting(startup) => Some(startup),
            Lifecycle::Failed { captured, .. } => captured.as_deref(),
            Lifecycle::Ready(_) => None,
        }
    }

    /// Eviction and the current owner capture raw startups, even for ready executors.
    /// No connection is needed to verify their grants. Missing evidence disables this slot.
    pub(crate) fn resume_config(
        &self,
        requested: &TurnEnvironmentSelection,
        owner: Option<&Self>,
    ) -> EnvironmentConfigState {
        if let Some(saved) = self.startup() {
            let grant = saved.effective_selection();
            if matches!(grant.config, EnvironmentConfigState::Failed(_)) {
                return grant.config;
            }
            // The same ordered roots can have different indices in the child's list.
            let roots = |s: &TurnEnvironmentSelection| {
                EnvironmentCapabilityRoots::collect([&s.selected_capability_roots])
            };
            if matches!(grant.config, EnvironmentConfigState::Ready(_))
                && saved.input_selection() == *requested
                && let Some(parent) = owner.and_then(Self::startup)
                && Arc::ptr_eq(
                    &parent.attachment.environment,
                    &saved.attachment.environment,
                )
                && parent.config_origin == saved.config_origin
                && parent.selection.has_same_workspace(&grant)
                && parent.effective_selection().config == grant.config
                && roots(&parent.selection) == roots(&grant)
            {
                return saved.config_origin.into_input_selection(grant).config;
            }
        }
        EnvironmentConfigState::Failed(
            "Cannot verify the original executor, workspace and permissions with the parent."
                .into(),
        )
    }

    /// A child can reuse the captured executor even while its configuration is pending.
    pub(super) fn executor_for_child(&self) -> Option<&Arc<Environment>> {
        match &self.lifecycle {
            Lifecycle::Ready(env) => Some(&env.attachment.environment),
            Lifecycle::Starting(env) => Some(&env.attachment.environment),
            Lifecycle::Failed { captured, .. } => captured
                .as_ref()
                .filter(|s| s.inherited_offline)
                .map(|s| &s.attachment.environment),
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
        if matches!(requested.config, EnvironmentConfigState::Pending) {
            return (
                None,
                self.startup()
                    .and_then(StartingTurnEnvironment::owner_configuration),
            );
        }
        let wants_ready = matches!(
            requested.config,
            EnvironmentConfigState::Ready(_) | EnvironmentConfigState::FromThread
        );
        let rebuild = self
            .executor_for_child()
            .is_some_and(|executor| !executor.is_remote())
            && shell_snapshot.should_rebuild_inherited();
        let mut ready = match self.lifecycle {
            Lifecycle::Ready(env) if wants_ready => ResolvedEnvironment {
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
            Lifecycle::Starting(starting)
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
