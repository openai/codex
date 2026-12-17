use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use async_channel::Receiver;
use async_channel::Sender;
use codex_environment_id::EnvironmentIdPair;
use codex_environment_id::RegisteredEnvironmentId;
use codex_exec_server::Environment;
use codex_exec_server::EnvironmentConnectionState;
use codex_exec_server::EnvironmentInfo;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerError;
use codex_exec_server::SelectedCapabilityRootsStatus;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::EnvironmentCapabilityRoots;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::MessageFileEnvironment;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_skills_extension::EnvironmentSkillRequirements;
use codex_state::SessionModelIdMapping;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use futures::stream::BoxStream;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

use crate::session::ExecutorDiscovery;
use crate::session::ThreadEnvironmentDefaults;
use crate::session::turn_context::ShellSnapshotCache;
use crate::session::turn_context::ShellSnapshotTask;
use crate::session::turn_context::TurnEnvironment;
use crate::shell::Shell;
use crate::shell_snapshot::ShellSnapshot;
use crate::shell_snapshot::SnapshotCredentialBrokerState;

mod attachment;
pub(crate) use attachment::EnvironmentAttachment;

// Reject pathological selected cwd values at the environment-selection boundary.
const MAX_TURN_ENVIRONMENT_CWD_BYTES: usize = 8 * 1024;

/// Records whether a normalized config should follow later thread setting updates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EnvironmentConfigOrigin {
    Thread,
    Owner,
}

impl EnvironmentConfigOrigin {
    /// Reconstructs the input form so another attachment boundary preserves config ownership.
    pub(crate) fn into_input_selection(
        self,
        mut selection: TurnEnvironmentSelection,
    ) -> TurnEnvironmentSelection {
        if self == Self::Thread {
            selection.config = EnvironmentConfigState::FromThread;
        }
        selection
    }

    pub(crate) fn selected_capability_roots(
        self,
        environment: &Environment,
        config: &EnvironmentConfig,
    ) -> Vec<SelectedCapabilityRoot> {
        match self {
            Self::Thread => environment.selected_capability_roots(),
            Self::Owner => config.selected_capability_roots.clone(),
        }
    }
}

/// Combines persisted thread roots with attachment roots in selection order.
///
/// A matching root from the current attachment refreshes its persisted location. Root IDs from
/// other environments and persisted roots absent from the attachment keep their existing location.
pub(crate) fn combine_selected_capability_roots(
    thread_roots: &[SelectedCapabilityRoot],
    sources: impl IntoIterator<Item = Vec<SelectedCapabilityRoot>>,
) -> Vec<SelectedCapabilityRoot> {
    let attachment_roots = sources.into_iter().flatten().collect::<Vec<_>>();
    let mut combined_roots = thread_roots
        .iter()
        .map(|thread_root| {
            let CapabilityRootLocation::Environment {
                environment_id: thread_environment_id,
                ..
            } = &thread_root.location;
            attachment_roots
                .iter()
                .find(|attachment_root| {
                    if attachment_root.id != thread_root.id {
                        return false;
                    }
                    let CapabilityRootLocation::Environment {
                        environment_id: attachment_environment_id,
                        ..
                    } = &attachment_root.location;
                    attachment_environment_id == thread_environment_id
                })
                .unwrap_or(thread_root)
                .clone()
        })
        .collect::<Vec<_>>();
    combined_roots.extend(attachment_roots);
    combined_roots
}

pub(crate) fn default_thread_environment_requests(
    environment_manager: &EnvironmentManager,
    cwd: &AbsolutePathBuf,
    workspace_roots: &[AbsolutePathBuf],
) -> Vec<TurnEnvironmentRequest> {
    environment_manager
        .default_environment_ids()
        .into_iter()
        .map(|environment_id| TurnEnvironmentRequest {
            environment_id,
            cwd: PathUri::from_abs_path(cwd),
            workspace_roots: workspace_roots.iter().map(PathUri::from_abs_path).collect(),
            config: EnvironmentConfigState::FromThread,
        })
        .collect()
}

/// Checks that environment IDs are registered and unique and that working directories are not too long.
pub fn validate_environment_ids_and_cwds<'a>(
    environment_manager: &EnvironmentManager,
    environments: impl IntoIterator<Item = (&'a str, &'a PathUri)>,
) -> CodexResult<()> {
    let mut environment_ids = HashSet::new();
    for (environment_id, cwd) in environments {
        if cwd.inferred_native_path_string().len() > MAX_TURN_ENVIRONMENT_CWD_BYTES {
            return Err(CodexErr::InvalidRequest(
                "turn environment working directory exceeds the maximum size".to_string(),
            ));
        }
        if !environment_ids.insert(environment_id) {
            return Err(CodexErr::InvalidRequest(format!(
                "duplicate turn environment id `{environment_id}`"
            )));
        }
        environment_manager
            .get_environment(environment_id)
            .ok_or_else(|| {
                CodexErr::InvalidRequest(format!("unknown turn environment id `{environment_id}`"))
            })?;
    }
    Ok(())
}

type TurnEnvironmentResult = Result<ResolvedEnvironment, Arc<ExecServerError>>;
type TurnEnvironmentResolution = Shared<BoxFuture<'static, TurnEnvironmentResult>>;
type PendingConfigurationResult = Result<EnvironmentConfig, String>;
pub(crate) type PendingConfiguration = Shared<BoxFuture<'static, PendingConfigurationResult>>;

fn pending_configuration(
    completion: &watch::Sender<Option<PendingConfigurationResult>>,
) -> PendingConfiguration {
    let mut receiver = completion.subscribe();
    async move {
        receiver
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|result| result.clone())
            .unwrap_or_else(|| Err("environment configuration was canceled".to_string()))
    }
    .boxed()
    .shared()
}

// Shared startup result used to build each turn's environment with its own config
// without restarting the connection or shell resolution.
#[derive(Clone)]
struct ResolvedEnvironment {
    shell: Option<Shell>,
    user_home_dir: Option<PathUri>,
    executor_platform_os: Option<String>,
    temporary_directories: Option<Vec<PathUri>>,
    shell_snapshot: ShellSnapshotTask,
    shell_snapshot_builder: ShellSnapshot,
    shell_snapshot_cache: ShellSnapshotCache,
    shell_snapshot_v2_supported: bool,
    installed_config: Option<EnvironmentConfig>,
}

impl ResolvedEnvironment {
    fn into_turn_environment(
        self,
        mut selection: TurnEnvironmentSelection,
        config_origin: EnvironmentConfigOrigin,
        attachment: Arc<EnvironmentAttachment>,
    ) -> Result<TurnEnvironment, String> {
        if matches!(selection.config, EnvironmentConfigState::Pending) {
            let config = self
                .installed_config
                .ok_or_else(|| "Environment configuration was not supplied.".to_string())?;
            selection.config = EnvironmentConfigState::Ready(config);
        }
        let mut environment =
            TurnEnvironment::from_attachment(selection, config_origin, attachment, self.shell);
        environment.executor_platform_os = self.executor_platform_os;
        environment.shell_snapshot = self.shell_snapshot;
        environment.shell_snapshot_builder = Some(Box::new(self.shell_snapshot_builder));
        environment.shell_snapshot_cache = self.shell_snapshot_cache;
        environment.shell_snapshot_v2_supported = self.shell_snapshot_v2_supported;
        environment.user_home_dir = self.user_home_dir;
        environment.temporary_directories = self.temporary_directories;
        Ok(environment)
    }
}

#[derive(Clone)]
struct SelectedTurnEnvironment {
    selection: TurnEnvironmentSelection,
    config_origin: EnvironmentConfigOrigin,
    attachment: Arc<EnvironmentAttachment>,
    // Only selections share this guard. A captured turn must not postpone detach.
    detach_on_drop: Arc<DropGuard>,
    resolution: TurnEnvironmentResolution,
    // Executor retries keep this session's wait for its first accepted configuration.
    pending_completion: Option<watch::Sender<Option<PendingConfigurationResult>>>,
    // Inherited until the owner replies, even across temporary configuration overrides.
    owner_config_result: Option<PendingConfiguration>,
    // Shared by the active and configured copies of one delegated selection. A fresh
    // selection has a distinct identity even when it uses the same executor.
    binding_id: Option<Arc<()>>,
}

#[derive(Clone)]
pub(crate) struct StartingTurnEnvironment {
    pub(crate) selection: TurnEnvironmentSelection,
    config_origin: EnvironmentConfigOrigin,
    resolution: TurnEnvironmentResolution,
    attachment: Arc<EnvironmentAttachment>,
    owner_config_result: Option<PendingConfiguration>,
}

/// Uses the current thread defaults when requested and records who owns later config updates.
fn resolve_selection_config(
    mut selection: TurnEnvironmentSelection,
    defaults: &ThreadEnvironmentDefaults,
) -> (TurnEnvironmentSelection, EnvironmentConfigOrigin) {
    let (config, origin) = match selection.config {
        EnvironmentConfigState::FromThread => (
            EnvironmentConfigState::Ready(defaults.for_selection(&selection)),
            EnvironmentConfigOrigin::Thread,
        ),
        config @ (EnvironmentConfigState::Ready(_)
        | EnvironmentConfigState::Pending
        | EnvironmentConfigState::Failed(_)) => (config, EnvironmentConfigOrigin::Owner),
    };
    selection.config = config;
    (selection, origin)
}

impl SelectedTurnEnvironment {
    fn same_binding(&self, other: &Self) -> bool {
        matches!((&self.binding_id, &other.binding_id), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
    }

    fn reselected_in(&self, configured: &[Self]) -> bool {
        self.binding_id.is_some()
            && configured.iter().any(|next| {
                next.selection.has_same_workspace(&self.selection) && !self.same_binding(next)
            })
    }

    // Pending configuration belongs to each attachment set; completed startup can be shared.
    fn for_turn(
        &self,
        attachment: Arc<EnvironmentAttachment>,
        detach_on_drop: Arc<DropGuard>,
        local_shell: &Shell,
        shell_snapshot: &ShellSnapshot,
        executor_discovery: Option<&Arc<ExecutorDiscovery>>,
    ) -> Self {
        if matches!(self.selection.config, EnvironmentConfigState::Pending) {
            // A terminal startup error can be shared. Only the configuration sender
            // belongs to the new attachment; retry policy is decided by the caller.
            if self.binding_id.is_some()
                && let Some(Err(_)) = self.resolution.clone().now_or_never()
            {
                return Self {
                    attachment,
                    detach_on_drop,
                    pending_completion: Some(watch::channel(None).0),
                    ..self.clone()
                };
            }
            return ThreadEnvironments::start_environment(
                self.selection.clone(),
                self.config_origin,
                attachment,
                detach_on_drop,
                self.owner_config_result.clone(),
                self.binding_id.clone(),
                /*pending_completion*/ None,
                local_shell,
                shell_snapshot,
                executor_discovery,
            );
        }
        Self {
            attachment,
            detach_on_drop,
            ..self.clone()
        }
    }

    fn refresh_thread_config(&mut self, defaults: &ThreadEnvironmentDefaults) {
        if self.config_origin == EnvironmentConfigOrigin::Thread {
            self.selection.config =
                EnvironmentConfigState::Ready(defaults.for_selection(&self.selection));
        }
    }
}

impl fmt::Debug for StartingTurnEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartingTurnEnvironment")
            .field("selection", &self.selection)
            .field("resolved", &self.resolution.peek().is_some())
            .finish_non_exhaustive()
    }
}

impl StartingTurnEnvironment {
    pub(crate) fn owner_configuration(&self) -> Option<PendingConfiguration> {
        if matches!(self.selection.config, EnvironmentConfigState::Pending) {
            self.owner_config_result.clone()
        } else {
            None
        }
    }

    #[tracing::instrument(
        name = "environments.wait_until_ready",
        skip_all,
        fields(environment_id = %self.selection.environment_id)
    )]
    pub(crate) async fn wait_until_ready(&self) -> Result<&Environment, Arc<ExecServerError>> {
        self.resolution.clone().await?;
        Ok(&self.attachment.environment)
    }
}

pub(crate) struct ThreadEnvironments {
    environment_manager: Arc<EnvironmentManager>,
    // Delegation survives a clear and reselection, but the chosen executor can change.
    delegated_ids: HashSet<String>,
    local_shell: Shell,
    shell_snapshot: ShellSnapshot,
    non_blocking_snapshots: bool,
    executor_discovery: Option<Arc<ExecutorDiscovery>>,
    state: Mutex<ThreadEnvironmentsState>,
    // Retain configured bindings independently of active-turn membership and cancellation.
    configured: Mutex<ThreadEnvironmentsState>,
}

struct ThreadEnvironmentsState {
    thread_defaults: ThreadEnvironmentDefaults,
    environments: Vec<SelectedTurnEnvironment>,
    connection_events: Option<ConnectionEventStreams>,
}

/// Forwards the active attachments' streams to their thread's event channel.
struct ConnectionEventStreams {
    streams: Sender<BoxStream<'static, Event>>,
    _task: AbortOnDropHandle<()>,
}

impl ConnectionEventStreams {
    fn new(tx_event: Sender<Event>) -> Self {
        let (streams, incoming) = async_channel::unbounded::<BoxStream<'static, Event>>();
        let task = tokio::spawn(async move {
            let events = incoming
                .flatten_unordered(/*limit*/ None)
                .take_until(tx_event.closed());
            tokio::pin!(events);
            while let Some(event) = events.next().await {
                if tx_event.send(event).await.is_err() {
                    break;
                }
            }
        });
        Self {
            streams,
            _task: AbortOnDropHandle::new(task),
        }
    }

    fn add(&self, events: Option<Receiver<Event>>, detached: &CancellationToken) {
        if let Some(events) = events {
            // A closed receiver can still yield events queued before detach.
            let events = events.take_until(detached.clone().cancelled_owned());
            let _ = self.streams.try_send(events.boxed());
        }
    }
}

#[derive(Clone, Copy)]
enum StartupRetry<'a> {
    AfterSelectionUpdate,
    AttachToThread,
    // Updating the running turn must not restart a separately configured delegated executor.
    AfterActiveUpdate(&'a [SelectedTurnEnvironment]),
    OnNewTurn {
        selected: &'a [TurnEnvironmentSelection],
        changed: bool,
    },
}

impl StartupRetry<'_> {
    fn should_restart(
        self,
        environment: &SelectedTurnEnvironment,
        config: &EnvironmentConfigState,
    ) -> bool {
        let delegated = environment.binding_id.is_some();
        let selected = match self {
            Self::AfterActiveUpdate(active)
                if delegated && !active.iter().any(|env| env.same_binding(environment)) =>
            {
                return false;
            }
            // Compare a delegated binding with its own configuration, not the previous
            // turn's binding. Adopting B does not itself change B's settings.
            Self::OnNewTurn { selected, changed }
                if !changed || (delegated && &environment.selection.config == config) =>
            {
                Some(selected)
            }
            _ => None,
        };
        if matches!(
            environment.selection.config,
            EnvironmentConfigState::Failed(_)
        ) {
            return selected.is_none();
        }
        // Avoid cloning a resolved environment on every healthy turn.
        if environment.resolution.peek().is_some_and(Result::is_ok) {
            return false;
        }
        match environment.resolution.clone().now_or_never() {
            Some(Err(error)) => match selected {
                None => true,
                Some(selected) => {
                    error.is_retryable_preparation_error()
                        && selected
                            .iter()
                            .any(|s| s.has_same_workspace(&environment.selection))
                }
            },
            Some(Ok(_)) | None => false,
        }
    }
}

fn registered_environment(manager: &EnvironmentManager, id: &str) -> Option<Arc<Environment>> {
    manager.get_environment(id).or_else(|| {
        tracing::warn!("skipping unknown turn environment `{id}`");
        None
    })
}

impl TurnEnvironmentState {
    /// Reuse completed startup without resolving a pending owner's configuration.
    fn inherit_startup(
        self,
        requested: &TurnEnvironmentSelection,
        executor: &Environment,
        shell_snapshot: &ShellSnapshot,
    ) -> (
        Option<TurnEnvironmentResolution>,
        Option<PendingConfiguration>,
    ) {
        let wants_ready = matches!(
            requested.config,
            EnvironmentConfigState::Ready(_) | EnvironmentConfigState::FromThread
        );
        let rebuild = !executor.is_remote() && shell_snapshot.should_rebuild_inherited();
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

impl ThreadEnvironments {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_selections(
        environment_manager: Arc<EnvironmentManager>,
        local_shell: Shell,
        thread_defaults: ThreadEnvironmentDefaults,
        shell_snapshot: ShellSnapshot,
        selections: &[TurnEnvironmentSelection],
        inherited: TurnEnvironmentSnapshot,
        non_blocking_snapshots: bool,
        executor_discovery: Option<Arc<ExecutorDiscovery>>,
    ) -> Self {
        if let Some(discovery) = &executor_discovery {
            discovery.ensure_capacity(selections.len());
        }
        let mut captured: HashMap<_, _> = inherited
            .environments
            .into_iter()
            .map(|env| (env.selection().environment_id.clone(), env))
            .collect();
        let mut delegated_ids = HashSet::new();
        let mut seen = HashSet::with_capacity(selections.len());
        let build = |requested: &TurnEnvironmentSelection| {
            let id = &requested.environment_id;
            let captured_binding = captured.remove(id).and_then(|env| {
                let executor = match &env {
                    TurnEnvironmentState::Ready(env) => &env.attachment.environment,
                    TurnEnvironmentState::Starting(env) => &env.attachment.environment,
                    TurnEnvironmentState::Failed { .. } => return None,
                };
                Some((Arc::clone(executor), env))
            });
            let (executor, inherited) = match captured_binding {
                Some((executor, env)) => {
                    delegated_ids.insert(id.clone());
                    (executor, Some(env))
                }
                None => (registered_environment(&environment_manager, id)?, None),
            };
            let binding_id = inherited.as_ref().map(|_| Arc::new(()));
            let (selection, config_origin) =
                resolve_selection_config(requested.clone(), &thread_defaults);
            let (attachment, guard, _) = EnvironmentAttachment::new(id, executor);
            let detach_on_drop = Arc::new(guard);
            // A workspace override keeps the executor but needs its own startup.
            let (resolution, owner) = inherited
                .filter(|env| env.selection().has_same_workspace(requested))
                .map(|env| env.inherit_startup(requested, &attachment.environment, &shell_snapshot))
                .unwrap_or_default();
            Some(if let Some(resolution) = resolution {
                SelectedTurnEnvironment {
                    selection,
                    config_origin,
                    attachment,
                    detach_on_drop,
                    resolution,
                    pending_completion: None,
                    owner_config_result: owner,
                    binding_id,
                }
            } else {
                Self::start_environment(
                    selection,
                    config_origin,
                    attachment,
                    detach_on_drop,
                    owner,
                    binding_id,
                    /*pending_completion*/ None,
                    &local_shell,
                    &shell_snapshot,
                    executor_discovery.as_ref(),
                )
            })
        };
        let environments = selections
            .iter()
            .filter(|env| seen.insert(&env.environment_id))
            .filter_map(build)
            .collect();
        Self {
            environment_manager,
            delegated_ids,
            local_shell,
            shell_snapshot,
            non_blocking_snapshots,
            executor_discovery,
            state: Mutex::new(ThreadEnvironmentsState {
                thread_defaults: thread_defaults.clone(),
                environments: Vec::new(),
                connection_events: None,
            }),
            configured: Mutex::new(ThreadEnvironmentsState {
                thread_defaults,
                environments,
                connection_events: None,
            }),
        }
    }

    /// Attach the initial active selection after `SessionConfigured` so clients see only later
    /// connection changes. Startup discovery uses the configured bindings until this point.
    pub(crate) fn activate_configured(&self, tx_event: Sender<Event>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let connection_events = ConnectionEventStreams::new(tx_event);
        state.environments = configured
            .environments
            .iter()
            .map(|environment| {
                let (attachment, detach_on_drop, events) = EnvironmentAttachment::new(
                    &environment.selection.environment_id,
                    Arc::clone(&environment.attachment.environment),
                );
                connection_events.add(events, &attachment.detached);
                environment.for_turn(
                    attachment,
                    Arc::new(detach_on_drop),
                    &self.local_shell,
                    &self.shell_snapshot,
                    self.executor_discovery.as_ref(),
                )
            })
            .collect();
        state.connection_events = Some(connection_events);
    }

    fn start_shell_snapshot_task(
        shell_snapshot: ShellSnapshot,
        environment: Arc<Environment>,
        cwd: PathUri,
        shell: Option<Shell>,
        config: &EnvironmentConfigState,
    ) -> ShellSnapshotTask {
        // Protected snapshots require the command's sandbox and are captured lazily.
        if shell_snapshot.should_rebuild_inherited() {
            return futures::future::ready(None).boxed().shared();
        }
        let EnvironmentConfigState::Ready(config) = config else {
            return futures::future::ready(None).boxed().shared();
        };
        let shell_snapshot = shell_snapshot
            .build(
                environment,
                cwd,
                shell,
                /*allow_login_shell*/ true,
                config.shell_environment_policy.clone(),
                /*sandbox*/ None,
            )
            .boxed()
            .shared();
        drop(tokio::spawn(
            shell_snapshot
                .clone()
                .in_current_span()
                .with_current_subscriber(),
        ));
        shell_snapshot
    }

    /// Updates the selected list before waking work that was waiting on the previous selection.
    pub(crate) fn update_selections(&self, environments: &[TurnEnvironmentSelection]) {
        self.apply_selections(environments, StartupRetry::AfterSelectionUpdate);
    }

    /// A new turn adopts explicit binding changes even when the selection values are unchanged.
    pub(crate) fn activate_selections(&self, environments: &[TurnEnvironmentSelection]) {
        let retry = StartupRetry::OnNewTurn {
            selected: environments,
            changed: environments != self.selections(),
        };
        self.apply_selections(environments, retry);
    }

    fn apply_selections(&self, environments: &[TurnEnvironmentSelection], retry: StartupRetry<'_>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let configured = self
                .configured
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(retry, StartupRetry::OnNewTurn { changed: false, .. })
                && !state.environments.iter().any(|env| {
                    env.reselected_in(&configured.environments)
                        || retry.should_restart(env, &env.selection.config)
                })
            {
                return;
            }
            self.update_selections_with_bindings(
                &mut state,
                environments,
                Some(&configured.environments),
                retry,
            );
        }
        // Retry configured bindings with their own settings, keeping turn-only changes temporary.
        let retry = match retry {
            StartupRetry::AfterSelectionUpdate => {
                StartupRetry::AfterActiveUpdate(&state.environments)
            }
            _ => retry,
        };
        self.apply_configured_selections(&self.configured_snapshot_now().all_selections(), retry);
    }

    /// Publish both lists under their locks. Reuse the prepared bindings for the active turn.
    pub(crate) fn update_thread_selections(
        &self,
        active: &[TurnEnvironmentSelection],
        inherited: &[TurnEnvironmentSelection],
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.update_selections_with_bindings(
            &mut configured,
            inherited,
            Some(&state.environments),
            StartupRetry::AttachToThread,
        );
        self.update_selections_with_bindings(
            &mut state,
            active,
            Some(&configured.environments),
            StartupRetry::AfterSelectionUpdate,
        );
    }

    /// Retains configured bindings without changing the active turn's attachments.
    pub(crate) fn update_configured_selections(&self, environments: &[TurnEnvironmentSelection]) {
        self.apply_configured_selections(environments, StartupRetry::AfterSelectionUpdate);
    }

    fn apply_configured_selections(
        &self,
        environments: &[TurnEnvironmentSelection],
        retry: StartupRetry<'_>,
    ) {
        let mut configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.update_selections_with_bindings(
            &mut configured,
            environments,
            /*bindings*/ None,
            retry,
        );
    }

    fn update_selections_with_bindings(
        &self,
        state: &mut ThreadEnvironmentsState,
        environments: &[TurnEnvironmentSelection],
        bindings: Option<&[SelectedTurnEnvironment]>,
        retry: StartupRetry<'_>,
    ) {
        let activating = matches!(retry, StartupRetry::OnNewTurn { .. }) && bindings.is_some();
        let bindings = bindings.unwrap_or_default();
        if let Some(discovery) = &self.executor_discovery {
            discovery.ensure_capacity(environments.len());
        }
        let ThreadEnvironmentsState {
            thread_defaults,
            environments: current,
            connection_events,
        } = state;
        let connection_events = connection_events.as_ref();
        let mut seen_environment_ids = HashSet::with_capacity(environments.len());
        let mut next = Vec::with_capacity(environments.len());
        let mut pending_completions = Vec::new();
        // Workspace and configuration changes preserve the attachment to the same executor.
        let attachment_for =
            |environment_id: &str,
             environment: &Arc<Environment>,
             connection_events: Option<&ConnectionEventStreams>| {
                current
                    .iter()
                    .find(|previous| {
                        previous.selection.environment_id == environment_id
                            && Arc::ptr_eq(&previous.attachment.environment, environment)
                    })
                    .map(|previous| {
                        (
                            Arc::clone(&previous.attachment),
                            Arc::clone(&previous.detach_on_drop),
                        )
                    })
                    .unwrap_or_else(|| {
                        let (attachment, guard, events) =
                            EnvironmentAttachment::new(environment_id, Arc::clone(environment));
                        if let Some(connection_events) = connection_events {
                            connection_events.add(events, &attachment.detached);
                        }
                        (attachment, Arc::new(guard))
                    })
            };
        for selected_environment in environments {
            if !seen_environment_ids.insert(selected_environment.environment_id.as_str()) {
                continue;
            }
            let same_workspace = |env: &&SelectedTurnEnvironment| {
                env.selection.has_same_workspace(selected_environment)
            };
            // Reattaching a cleared delegated ID must consult the registry.
            let binding = bindings.iter().find(same_workspace).filter(|env| {
                !matches!(retry, StartupRetry::AttachToThread) || env.binding_id.is_none()
            });
            let current_environment = current.iter().find(same_workspace).filter(|env| {
                !activating
                    || env.binding_id.is_none()
                    || binding.is_none_or(|next| env.same_binding(next))
            });
            let (selected_environment, config_origin) =
                resolve_selection_config(selected_environment.clone(), thread_defaults);
            let pending = matches!(selected_environment.config, EnvironmentConfigState::Pending);
            let reusable = current_environment.or(binding).filter(|env| {
                (!pending || matches!(env.selection.config, EnvironmentConfigState::Pending))
                    && !retry.should_restart(env, &selected_environment.config)
            });
            // Complete existing waits after publishing the selection, or keep waiting on a retry.
            let mut apply_config = |completion| {
                let result = match &selected_environment.config {
                    EnvironmentConfigState::Ready(config) => Ok(config.clone()),
                    EnvironmentConfigState::Failed(error) => Err(error.clone()),
                    EnvironmentConfigState::FromThread | EnvironmentConfigState::Pending => {
                        return Some(completion);
                    }
                };
                pending_completions.push((completion, result));
                None
            };
            if let Some(environment) = reusable {
                let mut environment = if current_environment.is_some() {
                    environment.clone()
                } else {
                    let (attachment, detach_on_drop) = attachment_for(
                        &selected_environment.environment_id,
                        &environment.attachment.environment,
                        connection_events,
                    );
                    environment.for_turn(
                        attachment,
                        detach_on_drop,
                        &self.local_shell,
                        &self.shell_snapshot,
                        self.executor_discovery.as_ref(),
                    )
                };
                environment.pending_completion =
                    environment.pending_completion.and_then(apply_config);
                let shell_settings_changed = matches!(
                    (&environment.selection.config, &selected_environment.config),
                    (EnvironmentConfigState::Ready(previous), EnvironmentConfigState::Ready(current))
                        if previous.allow_login_shell != current.allow_login_shell
                            || previous.shell_environment_policy != current.shell_environment_policy
                );
                environment.selection = selected_environment;
                environment.config_origin = config_origin;
                if shell_settings_changed
                    && !environment.attachment.environment.is_remote()
                    && self.shell_snapshot.should_rebuild_inherited()
                    && let Some(Ok(resolved)) = environment.resolution.clone().now_or_never()
                {
                    self.restart_shell_snapshot(&mut environment, resolved);
                }
                next.push(environment);
                continue;
            }

            let environment_id = &selected_environment.environment_id;
            let delegated = self.delegated_ids.contains(environment_id);
            // A failed reselection leaves no configured executor to pin for a new startup.
            let current_environment =
                current_environment.filter(|_| !activating || !delegated || binding.is_some());
            let previous = current_environment.or(binding);
            let Some(environment) = previous
                .filter(|_| delegated)
                .map(|env| Arc::clone(&env.attachment.environment))
                .or_else(|| registered_environment(&self.environment_manager, environment_id))
            else {
                // Removal leaves existing children waiting for this owner's reply.
                if let Some(sender) =
                    current_environment.and_then(|env| env.pending_completion.clone())
                {
                    drop(apply_config(sender));
                }
                continue;
            };
            let binding_id = delegated.then(|| {
                previous
                    .and_then(|env| env.binding_id.clone())
                    .unwrap_or_default()
            });
            let (attachment, detach_on_drop) =
                attachment_for(environment_id, &environment, connection_events);
            // A child inherited the original executor's wait. A replacement must
            // neither complete that wait nor carry it into its own startup.
            let pending_completion = current_environment
                .filter(|env| Arc::ptr_eq(&env.attachment, &attachment))
                .and_then(|env| env.pending_completion.clone())
                .and_then(apply_config);
            let selected = Self::start_environment(
                selected_environment,
                config_origin,
                attachment,
                detach_on_drop,
                previous.and_then(|env| env.owner_config_result.clone()),
                binding_id,
                pending_completion,
                &self.local_shell,
                &self.shell_snapshot,
                self.executor_discovery.as_ref(),
            );
            next.push(selected);
        }
        // Install the new selection before dropping the guards for removed attachments.
        drop(std::mem::replace(current, next));

        // Publish after installing the new list, including pending bindings replaced by retries.
        for (completion, result) in pending_completions {
            completion.send_if_modified(|current| {
                if current.is_some() {
                    return false;
                }
                *current = Some(result);
                true
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_environment(
        selection: TurnEnvironmentSelection,
        config_origin: EnvironmentConfigOrigin,
        attachment: Arc<EnvironmentAttachment>,
        detach_on_drop: Arc<DropGuard>,
        owner_config_result: Option<PendingConfiguration>,
        binding_id: Option<Arc<()>>,
        pending_completion: Option<watch::Sender<Option<PendingConfigurationResult>>>,
        local_shell: &Shell,
        shell_snapshot: &ShellSnapshot,
        executor_discovery: Option<&Arc<ExecutorDiscovery>>,
    ) -> SelectedTurnEnvironment {
        let (pending_completion, configuration_ready) =
            if matches!(selection.config, EnvironmentConfigState::Pending) {
                let sender =
                    pending_completion.unwrap_or_else(|| watch::channel(/*init*/ None).0);
                let result = pending_configuration(&sender);
                (Some(sender), Some(result))
            } else {
                (None, None)
            };
        let executor_discovery = executor_discovery.filter(|_| attachment.environment.is_remote());
        // Deferred turns can sample while this attachment is preparing its inventory.
        let (task, resolution) = {
            let selection = selection.clone();
            let attachment = Arc::clone(&attachment);
            let local_shell = local_shell.clone();
            let shell_snapshot = shell_snapshot.clone();
            let executor_discovery = executor_discovery.cloned();
            async move {
                let resolved = Self::resolve_environment(
                    selection.clone(),
                    Arc::clone(&attachment.environment),
                    local_shell,
                    shell_snapshot,
                    configuration_ready,
                )
                .await?;
                if let Some(discovery) = executor_discovery {
                    let selected = resolved
                        .clone()
                        .into_turn_environment(selection, config_origin, Arc::clone(&attachment))
                        .map_err(|error| Arc::new(ExecServerError::Protocol(error)))?;
                    discovery.prewarm(&selected).await;
                }
                Ok(resolved)
            }
            .remote_handle()
        };
        drop(tokio::spawn(
            task.in_current_span().with_current_subscriber(),
        ));
        let resolution = resolution.boxed().shared();
        SelectedTurnEnvironment {
            selection,
            config_origin,
            attachment,
            detach_on_drop,
            resolution,
            pending_completion,
            owner_config_result,
            binding_id,
        }
    }

    /// Subscribe only to the owners of the bindings actually installed at startup.
    pub(crate) fn inherited_configurations(
        &self,
    ) -> Vec<(TurnEnvironmentSelection, PendingConfiguration)> {
        self.configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .environments
            .iter()
            .filter_map(|env| {
                env.owner_config_result
                    .clone()
                    .map(|owner| (env.selection.clone(), owner))
            })
            .collect()
    }

    /// A turn-only config override must not consume the owner's reply. Retire it
    /// when delivered, even if neither copy is pending at that instant.
    pub(crate) fn finish_inherited_configuration(&self, selection: &TurnEnvironmentSelection) {
        for state in [&self.state, &self.configured] {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(env) = state
                .environments
                .iter_mut()
                .find(|env| env.selection.has_same_workspace(selection))
            {
                env.owner_config_result = None;
            }
        }
    }

    /// Direct updates belong to the reselected binding. An inherited reply can
    /// only finish the active or configured copy that still follows its owner.
    pub(crate) fn configuration_targets(
        &self,
        selection: &TurnEnvironmentSelection,
        inherited: bool,
    ) -> (bool, bool) {
        if !self.delegated_ids.contains(&selection.environment_id) {
            return (!inherited, !inherited);
        }
        let active = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let matches = |env: &&SelectedTurnEnvironment| env.selection.has_same_workspace(selection);
        let active = active.environments.iter().find(matches);
        if inherited {
            let configured = configured.environments.iter().find(matches);
            return (
                active.is_some_and(|env| env.owner_config_result.is_some()),
                configured.is_some_and(|env| env.owner_config_result.is_some()),
            );
        }
        let reselected = active.is_some_and(|env| env.reselected_in(&configured.environments));
        (!reselected, true)
    }

    /// Projects canonical selections back to caller input form without losing config ownership.
    pub(crate) fn selections(&self) -> Vec<TurnEnvironmentSelection> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .environments
            .iter()
            .map(|environment| {
                environment
                    .config_origin
                    .into_input_selection(environment.selection.clone())
            })
            .collect()
    }

    /// A turn can temporarily select different executors from the thread defaults.
    pub(crate) fn invalidate_mcp_inputs(&self) {
        let reloaded_at = tokio::time::Instant::now();
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for selected in state.environments.iter().chain(&configured.environments) {
            selected
                .attachment
                .environment
                .invalidate_mcp_inputs(reloaded_at);
        }
    }

    /// Returns installed owner configuration without treating pending attachments as ready.
    pub(crate) fn default_config_for(
        selections: &[TurnEnvironmentSelection],
    ) -> Option<&EnvironmentConfig> {
        let [only] = selections else {
            return None;
        };
        match &only.config {
            EnvironmentConfigState::Ready(config) => Some(config),
            EnvironmentConfigState::FromThread
            | EnvironmentConfigState::Pending
            | EnvironmentConfigState::Failed(_) => None,
        }
    }

    pub(crate) fn default_workspace_roots_for(
        selections: &[TurnEnvironmentSelection],
    ) -> Vec<AbsolutePathBuf> {
        let [selection] = selections else {
            return Vec::new();
        };
        selection
            .workspace_roots
            .iter()
            .filter_map(|root| root.to_abs_path().ok())
            .collect()
    }

    /// Changes the defaults inherited by all selected and later-added environments. A step that
    /// already captured its environments keeps the previous values.
    pub(crate) fn set_active_thread_defaults(&self, defaults: EnvironmentConfig) {
        self.set_thread_defaults(&self.state, defaults);
    }

    pub(crate) fn set_configured_thread_defaults(&self, defaults: EnvironmentConfig) {
        self.set_thread_defaults(&self.configured, defaults);
    }

    fn set_thread_defaults(
        &self,
        state: &Mutex<ThreadEnvironmentsState>,
        defaults: EnvironmentConfig,
    ) {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        let ThreadEnvironmentsState {
            thread_defaults,
            environments,
            ..
        } = &mut *state;
        if thread_defaults.common == defaults {
            return;
        }
        thread_defaults.common = defaults;
        for environment in environments.iter_mut() {
            let shell_settings_changed = environment.config_origin
                == EnvironmentConfigOrigin::Thread
                && matches!(
                    &environment.selection.config,
                    EnvironmentConfigState::Ready(previous)
                        if previous.allow_login_shell != thread_defaults.common.allow_login_shell
                            || previous.shell_environment_policy != thread_defaults.common.shell_environment_policy
                );
            environment.refresh_thread_config(thread_defaults);
            if shell_settings_changed
                && !environment.attachment.environment.is_remote()
                && self.shell_snapshot.should_rebuild_inherited()
                && let Some(Ok(resolved)) = environment.resolution.clone().now_or_never()
            {
                self.restart_shell_snapshot(environment, resolved);
            }
        }
    }

    pub(crate) fn set_snapshot_credential_broker(&self, broker: SnapshotCredentialBrokerState) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut configured = self
            .configured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.shell_snapshot.set_credential_broker(broker) {
            return;
        }

        for selected in state
            .environments
            .iter_mut()
            .chain(&mut configured.environments)
        {
            if !selected.attachment.environment.is_remote()
                && let Some(Ok(resolved)) = selected.resolution.clone().now_or_never()
            {
                self.restart_shell_snapshot(selected, resolved);
            }
        }
    }

    fn restart_shell_snapshot(
        &self,
        selected: &mut SelectedTurnEnvironment,
        resolved: ResolvedEnvironment,
    ) {
        let shell_snapshot = Self::start_shell_snapshot_task(
            self.shell_snapshot.clone(),
            Arc::clone(&selected.attachment.environment),
            selected.selection.cwd.clone(),
            resolved.shell.clone(),
            &selected.selection.config,
        );
        selected.resolution = futures::future::ready(Ok(ResolvedEnvironment {
            shell_snapshot,
            shell_snapshot_cache: Arc::default(),
            shell_snapshot_v2_supported: cfg!(unix)
                && !self.shell_snapshot.should_rebuild_inherited(),
            ..resolved
        }))
        .boxed()
        .shared();
    }

    /// Combines persisted thread roots with installed attachment roots, keeping
    /// thread roots first and hiding attachments that are not ready yet.
    pub(crate) fn inspect_selected_capability_roots(
        &self,
        thread_selected_capability_roots: &[SelectedCapabilityRoot],
    ) -> SelectedCapabilityRootsStatus {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let environments = &state.environments;
        let mut selected_capability_roots = combine_selected_capability_roots(
            thread_selected_capability_roots,
            environments.iter().filter_map(|environment| {
                let EnvironmentConfigState::Ready(config) = &environment.selection.config else {
                    return None;
                };
                Some(
                    environment
                        .config_origin
                        .selected_capability_roots(&environment.attachment.environment, config),
                )
            }),
        );
        let mut seen_root_ids = HashSet::with_capacity(selected_capability_roots.len());
        selected_capability_roots.retain(|root| seen_root_ids.insert(root.id.clone()));

        let mut status = self
            .environment_manager
            .inspect_selected_capability_roots(&selected_capability_roots);
        status.ready_roots.retain(|root| {
            let CapabilityRootLocation::Environment { environment_id, .. } = &root.location;
            environments
                .iter()
                .find(|environment| &environment.selection.environment_id == environment_id)
                .is_none_or(|environment| {
                    matches!(environment.resolution.clone().now_or_never(), Some(Ok(_)))
                })
        });
        status
    }

    #[tracing::instrument(
        name = "environments.resolve",
        skip_all,
        fields(
            environment_id = %selection.environment_id,
            remote = environment.is_remote(),
            configuration_pending = configuration_ready.is_some(),
        )
    )]
    async fn resolve_environment(
        selection: TurnEnvironmentSelection,
        environment: Arc<Environment>,
        local_shell: Shell,
        shell_snapshot: ShellSnapshot,
        configuration_ready: Option<PendingConfiguration>,
    ) -> TurnEnvironmentResult {
        let environment_id = &selection.environment_id;
        if let EnvironmentConfigState::Failed(error) = &selection.config {
            return Err(Arc::new(ExecServerError::Protocol(error.clone())));
        }

        // Wait for the shared executor connection.
        let connection_ready = async {
            environment.wait_until_ready().await.map_err(|error| {
                tracing::warn!("turn environment `{environment_id}` failed to start: {error}");
                Arc::new(error)
            })
        };
        // Wait for this thread to accept the configuration, if pending.
        let configuration_ready = async move {
            let Some(configuration_ready) = configuration_ready else {
                return Ok(None);
            };
            configuration_ready
                .await
                .map(Some)
                .map_err(|error| Arc::new(ExecServerError::Protocol(error)))
        };
        // Resolve the attachment only after both prerequisites are ready.
        let ((), installed_config) = tokio::try_join!(connection_ready, configuration_ready)?;
        let executor_platform_os;
        let (shell, user_home_dir, temporary_dirs, snapshot_v2) = if environment.is_remote() {
            match environment.info().await {
                Ok(info) => {
                    executor_platform_os = info.platform_os;
                    let user_home_dir = info.user_home_dir;
                    let temporary_directories = info.temporary_directories;
                    let shell_snapshot_v2_supported = info.capabilities.shell_snapshot_v2;
                    let shell = match Shell::from_environment_shell_info(info.shell) {
                        Ok(shell) => Some(shell),
                        Err(err) => {
                            tracing::warn!(
                                "failed to resolve shell for environment `{environment_id}`: {err}"
                            );
                            None
                        }
                    };
                    (
                        shell,
                        user_home_dir,
                        temporary_directories,
                        shell_snapshot_v2_supported,
                    )
                }
                Err(err) => {
                    executor_platform_os = None;
                    tracing::warn!("failed to get info for environment `{environment_id}`: {err}");
                    (None, None, None, false)
                }
            }
        } else {
            executor_platform_os = Some(std::env::consts::OS.to_string());
            (
                Some(local_shell),
                PathUri::from_host_native_path("~").ok(),
                Some(EnvironmentInfo::local_temporary_directories()),
                cfg!(unix),
            )
        };
        let shell_snapshot_builder = shell_snapshot.clone();
        let snapshot_config = installed_config
            .clone()
            .map(EnvironmentConfigState::Ready)
            .unwrap_or(selection.config);
        let task = Self::start_shell_snapshot_task(
            shell_snapshot,
            Arc::clone(&environment),
            selection.cwd,
            shell.clone(),
            &snapshot_config,
        );
        let shell_snapshot_v2_supported = snapshot_v2
            && (environment.is_remote() || !shell_snapshot_builder.should_rebuild_inherited());
        Ok(ResolvedEnvironment {
            shell,
            user_home_dir,
            executor_platform_os,
            temporary_directories: temporary_dirs,
            shell_snapshot: task,
            shell_snapshot_builder,
            shell_snapshot_cache: Arc::default(),
            shell_snapshot_v2_supported,
            installed_config,
        })
    }

    /// Captures the selected list immediately, then returns a future that may wait for setup.
    /// This lets callers release their locks before waiting without accidentally using a newer
    /// selection. The trace still covers the setup wait itself.
    pub(crate) fn snapshot(
        &self,
    ) -> impl Future<Output = TurnEnvironmentSnapshot> + Send + 'static {
        self.resolve_snapshot(self.snapshot_now())
    }

    /// Copies the current selection without waiting for any executor to connect.
    pub(crate) fn snapshot_now(&self) -> TurnEnvironmentSnapshot {
        Self::snapshot_state(&self.state).refresh_readiness()
    }

    /// Captures configured bindings without resolving readiness or losing config ownership.
    /// Inheritance and eviction retain these bindings; execution and validation resolve a view.
    pub(crate) fn configured_snapshot_now(&self) -> TurnEnvironmentSnapshot {
        Self::snapshot_state(&self.configured)
    }

    fn snapshot_state(state: &Mutex<ThreadEnvironmentsState>) -> TurnEnvironmentSnapshot {
        // Keep the startup results, but not the senders that would keep removed Pending work alive.
        let environments = state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .environments
            .iter()
            .map(|environment| {
                TurnEnvironmentState::Starting(StartingTurnEnvironment {
                    selection: environment.selection.clone(),
                    config_origin: environment.config_origin,
                    resolution: environment.resolution.clone(),
                    attachment: Arc::clone(&environment.attachment),
                    owner_config_result: if matches!(
                        environment.selection.config,
                        EnvironmentConfigState::Pending
                    ) {
                        environment.owner_config_result.clone().or_else(|| {
                            environment
                                .pending_completion
                                .as_ref()
                                .map(pending_configuration)
                        })
                    } else {
                        None
                    },
                })
            })
            .collect();
        TurnEnvironmentSnapshot { environments }
    }

    /// Applies the same startup policy to an already captured selection without adopting newer ones.
    #[tracing::instrument(
        name = "environments.snapshot",
        skip_all,
        fields(
            environment_count = snapshot.environments.len(),
            non_blocking = non_blocking_snapshots,
        )
    )]
    pub(crate) fn resolve_snapshot(
        &self,
        snapshot: TurnEnvironmentSnapshot,
    ) -> impl Future<Output = TurnEnvironmentSnapshot> + Send + 'static {
        let non_blocking_snapshots = self.non_blocking_snapshots;
        async move {
            if !non_blocking_snapshots {
                for starting in snapshot.starting() {
                    if !matches!(starting.selection.config, EnvironmentConfigState::Pending) {
                        let _ = starting.wait_until_ready().await;
                    }
                }
            }
            // An earlier environment may have become ready while we waited for a later one.
            snapshot.refresh_readiness()
        }
    }

    pub(crate) fn environment_manager(&self) -> Arc<EnvironmentManager> {
        Arc::clone(&self.environment_manager)
    }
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
}

/// Existing environment bindings captured for a turn. Internal child threads can
/// retain these bindings without resolving a different set of environments.
#[derive(Clone, Debug, Default)]
pub struct TurnEnvironmentSnapshot {
    // Keep every selected environment, including failures, in its original order.
    pub(crate) environments: Vec<TurnEnvironmentState>,
}

/// A lossy native path could resolve a relative link in a different directory.
fn message_file_path(path: &PathUri) -> Option<LegacyAppPathString> {
    let native = LegacyAppPathString::from(path.clone());
    (native.to_inferred_path_uri().as_ref() == Some(path)).then_some(native)
}

impl TurnEnvironmentSnapshot {
    pub(crate) fn registered_ids(&self) -> impl Iterator<Item = RegisteredEnvironmentId> + '_ {
        self.environments
            .iter()
            .map(|state| RegisteredEnvironmentId::new(&state.selection().environment_id))
    }

    /// Resolve aliases in captured selection order, including starting and failed executors.
    pub async fn environment_ids(
        &self,
        mapping: &SessionModelIdMapping,
    ) -> CodexResult<Vec<EnvironmentIdPair>> {
        let mut ids = Vec::with_capacity(self.environments.len());
        for registered in self.registered_ids() {
            let id = mapping.get_or_assign(registered).await.map_err(|error| {
                CodexErr::Fatal(format!("failed to assign environment ID: {error:#}"))
            })?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// Keeps the original root order for child threads and saved history.
    pub(crate) fn selected_capability_roots(&self) -> Vec<SelectedCapabilityRoot> {
        EnvironmentCapabilityRoots::collect(
            self.environments
                .iter()
                .map(|environment| &environment.selection().selected_capability_roots),
        )
    }

    pub(crate) fn has_full_access(
        &self,
        approval_policy: AskForApproval,
        thread_profile: &PermissionProfile,
    ) -> bool {
        codex_protocol::protocol::has_full_access(
            approval_policy,
            thread_profile,
            self.refresh_readiness()
                .environments
                .iter()
                .map(|environment| match environment {
                    TurnEnvironmentState::Ready(environment) => &environment.selection.config,
                    TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => {
                        &EnvironmentConfigState::Pending
                    }
                }),
        )
    }

    /// Promotes completed startup work without adopting newer thread selections.
    pub(crate) fn refresh_readiness(&self) -> Self {
        let environments = self
            .environments
            .iter()
            .map(|environment| match environment {
                TurnEnvironmentState::Ready(environment) => {
                    TurnEnvironmentState::Ready(environment.clone())
                }
                TurnEnvironmentState::Starting(environment) => {
                    TurnEnvironmentState::from_resolution(
                        environment.clone(),
                        environment.resolution.clone().now_or_never(),
                    )
                }
                TurnEnvironmentState::Failed { .. } => environment.clone(),
            })
            .collect();
        Self { environments }
    }

    pub(crate) fn turn_environments(&self) -> impl Iterator<Item = &TurnEnvironment> {
        self.environments.iter().filter_map(|environment| {
            let TurnEnvironmentState::Ready(environment) = environment else {
                return None;
            };
            Some(environment)
        })
    }

    pub(crate) fn starting(&self) -> impl Iterator<Item = &StartingTurnEnvironment> {
        self.environments.iter().filter_map(|environment| {
            let TurnEnvironmentState::Starting(environment) = environment else {
                return None;
            };
            Some(environment)
        })
    }

    pub(crate) fn ready_environment_handles(&self) -> HashMap<String, Arc<Environment>> {
        self.turn_environments()
            .map(|environment| {
                (
                    environment.selection.environment_id.clone(),
                    Arc::clone(environment.environment()),
                )
            })
            .collect()
    }

    /// Unavailable selections reserve their IDs so discovery cannot substitute a registry handle.
    pub(crate) fn captured_environments(&self) -> HashMap<String, Option<Arc<Environment>>> {
        self.environments
            .iter()
            .map(|state| {
                let handle = match state {
                    TurnEnvironmentState::Ready(env) => Some(env.environment().clone()),
                    TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => None,
                };
                (state.selection().environment_id.clone(), handle)
            })
            .collect()
    }

    /// Select by identity before checking readiness. Never consult the live registry here.
    pub(crate) fn resolve_env(
        &self,
        target: Option<&str>,
    ) -> Result<&TurnEnvironment, ResolveEnvError> {
        let state = match (target, self.environments.as_slice()) {
            (Some(id), selections) => selections
                .iter()
                .find(|state| state.selection().environment_id == id)
                .ok_or_else(|| ResolveEnvError::NotSelected(id.to_owned()))?,
            (None, []) => return Err(ResolveEnvError::NoSelection),
            (None, [only]) => only,
            (None, _) => return Err(ResolveEnvError::TargetRequired),
        };
        match state {
            TurnEnvironmentState::Ready(environment) => Ok(environment),
            TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => Err(
                ResolveEnvError::Unavailable(state.selection().environment_id.clone()),
            ),
        }
    }

    /// Resolve file links against the environment that produced this message.
    /// The live selection may already have changed by the time the item completes.
    pub(crate) fn message_file_environment(&self) -> Option<MessageFileEnvironment> {
        let environment = self.resolve_env(/*target*/ None).ok()?;
        if !environment.environment().is_remote() {
            return None;
        }
        let cwd = message_file_path(environment.cwd())?;
        let workspace_roots = match environment.workspace_roots() {
            [] => vec![cwd.clone()],
            roots => roots.iter().filter_map(message_file_path).collect(),
        };
        if workspace_roots.is_empty() {
            return None;
        }
        Some(MessageFileEnvironment {
            environment_id: environment.selection.environment_id.clone(),
            cwd: Some(cwd),
            workspace_roots,
        })
    }

    pub(crate) fn default_workspace_root_uris(&self) -> &[PathUri] {
        match self.environments.as_slice() {
            [only] => &only.selection().workspace_roots,
            _ => &[],
        }
    }

    pub(crate) fn permission_profile_or_else(
        &self,
        fallback: impl FnOnce() -> PermissionProfile,
    ) -> PermissionProfile {
        self.resolve_env(/*target*/ None).map_or_else(
            |_| fallback(),
            TurnEnvironment::permission_profile_with_workspace_roots,
        )
    }

    pub(crate) fn local(&self) -> Option<&TurnEnvironment> {
        self.turn_environments()
            .find(|environment| !environment.environment().is_remote())
    }

    pub(crate) fn local_environment_cwd(&self) -> Option<AbsolutePathBuf> {
        self.local_selection()
            .and_then(|selection| selection.cwd.to_abs_path().ok())
    }

    /// The local workspace remains host-owned while its executor is still starting.
    pub(crate) fn local_selection(&self) -> Option<&TurnEnvironmentSelection> {
        self.environments
            .iter()
            .find_map(|environment| match environment {
                TurnEnvironmentState::Ready(environment)
                    if !environment.environment().is_remote() =>
                {
                    Some(&environment.selection)
                }
                TurnEnvironmentState::Ready(_) => None,
                TurnEnvironmentState::Starting(environment)
                    if environment.selection.environment_id
                        == codex_exec_server::LOCAL_ENVIRONMENT_ID =>
                {
                    Some(&environment.selection)
                }
                TurnEnvironmentState::Starting(_) | TurnEnvironmentState::Failed { .. } => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn default_environment(&self) -> Option<Arc<codex_exec_server::Environment>> {
        self.resolve_env(/*target*/ None)
            .ok()
            .map(|environment| Arc::clone(environment.environment()))
    }

    pub(crate) fn to_selections(&self) -> Vec<TurnEnvironmentSelection> {
        // TODO(anp): Keep unavailable selections so a delegated turn can't gain a default.
        self.turn_environments()
            .map(TurnEnvironment::selection)
            .collect()
    }

    /// Captures requirements from the selected registration even when connection setup fails.
    pub(crate) fn required_skills(&self) -> impl Iterator<Item = EnvironmentSkillRequirements<'_>> {
        self.environments.iter().filter_map(|environment| {
            let (selection, required) = match environment {
                TurnEnvironmentState::Ready(environment) => (
                    &environment.selection,
                    environment.environment().required_skills(),
                ),
                TurnEnvironmentState::Starting(environment) => (
                    &environment.selection,
                    environment.attachment.environment.required_skills(),
                ),
                TurnEnvironmentState::Failed {
                    selection,
                    required_skills,
                    ..
                } => (selection, required_skills.as_slice()),
            };
            if required.is_empty() {
                None
            } else {
                Some(EnvironmentSkillRequirements {
                    environment_id: &selection.environment_id,
                    skill_names: required,
                })
            }
        })
    }

    /// Select from the captured bindings, never the global executor registry.
    pub(crate) fn select_for_child(&self, ids: &[String]) -> Result<Self, String> {
        let mut seen = HashSet::new();
        let ready = self.refresh_readiness();
        let mut environments = Vec::with_capacity(ids.len());
        for id in ids {
            if !seen.insert(id) {
                return Err(format!("duplicate environment id `{id}`"));
            }
            let environment = ready.resolve_env(Some(id)).map_err(|err| err.to_string())?;
            environments.push(TurnEnvironmentState::Ready(environment.clone()));
        }
        Ok(Self { environments })
    }

    /// Requests for native children retain ready and starting attachments from their spawning step.
    pub(crate) fn inheritable_requests(&self) -> Vec<TurnEnvironmentRequest> {
        self.environments
            .iter()
            .filter_map(|environment| match environment {
                TurnEnvironmentState::Ready(environment) => Some(environment.selection()),
                TurnEnvironmentState::Starting(environment) => Some(
                    environment
                        .config_origin
                        .into_input_selection(environment.selection.clone()),
                ),
                TurnEnvironmentState::Failed { .. } => None,
            })
            .map(TurnEnvironmentSelection::into_request)
            .collect()
    }

    /// Returns every captured selection, including those still starting or unable to connect.
    pub(crate) fn all_selections(&self) -> Vec<TurnEnvironmentSelection> {
        self.environments
            .iter()
            .map(|environment| match environment {
                TurnEnvironmentState::Ready(environment) => environment.selection(),
                TurnEnvironmentState::Starting(environment) => environment
                    .config_origin
                    .into_input_selection(environment.selection.clone()),
                TurnEnvironmentState::Failed { selection, .. } => selection.clone(),
            })
            .collect()
    }

    pub(crate) fn single_local_environment(&self) -> Option<&TurnEnvironment> {
        self.resolve_env(/*target*/ None)
            .ok()
            .filter(|env| !env.environment().is_remote())
    }

    pub(crate) fn single_local_environment_cwd(&self) -> Option<AbsolutePathBuf> {
        // TODO(anp): Migrate local-environment consumers to PathUri so this compatibility
        // conversion can be removed.
        self.single_local_environment()?.cwd().to_abs_path().ok()
    }
}

#[cfg(test)]
#[path = "environment_selection_snapshot_tests.rs"]
mod snapshot_tests;

#[cfg(test)]
#[path = "environment_connection_tests.rs"]
mod connection_tests;

#[cfg(test)]
#[path = "environment_selection_tests.rs"]
mod tests;
