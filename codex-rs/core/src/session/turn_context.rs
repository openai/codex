mod continuation_cyber_access_program;

use continuation_cyber_access_program::ContinuationCyberAccessProgram;
pub(crate) use continuation_cyber_access_program::PredictionSource;
pub(crate) use continuation_cyber_access_program::record_prediction_source;

use super::step_settings::ResolvedStepSettings;
use super::token_budget::has_explicit_settings;
use super::token_budget::resolve_token_budget;
use super::*;
use crate::config::TokenBudgetConfig;
use crate::cyber_access_program;
use crate::environment_selection::EnvironmentAttachment;
use crate::environment_selection::EnvironmentConfigOrigin;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::exec_policy::AllowPrefixRules;
use crate::shell_snapshot::ShellSnapshot;
use crate::shell_snapshot::ShellSnapshotFile;
use crate::shell_snapshot::ShellSnapshotSandbox;
use crate::skills::HostSkillDiscovery;
use crate::state::RunningTurn;
use crate::tools::sandboxing::configured_windows_sandbox_selection;
use crate::tools::sandboxing::executor_windows_sandbox_selection;
use crate::turn_metadata::TurnGitEnrichment;
use arc_swap::ArcSwap;
use codex_core_plugins::PluginCommandAttribution;
use codex_core_plugins::ResolvedPluginMetricsOperation;
use codex_core_plugins::TrustedPluginRoots;
use codex_exec_server::Environment;
use codex_exec_server::ExecutorFileSystem;
use codex_extension_api::SelectedPluginSnapshot;
use codex_extension_api::SessionIsolation;
use codex_file_system::EnvironmentAccess;
use codex_file_system::FileSystemEnvironmentAccessor;
use codex_file_system::FileSystemSandboxContext;
use codex_model_provider::SharedModelProvider;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::sandbox::SandboxOverride;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_sandboxing::policy_transforms::effective_permission_profile;
use codex_sandboxing::policy_transforms::merge_permission_profiles;
use codex_skills_extension::HostSkillsSnapshot;
use codex_skills_extension::SkillLoadOutcome;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::Platform;
use codex_utils_plugins::PluginIdentity;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tracing::instrument;

pub(crate) type ShellSnapshotTask = Shared<BoxFuture<'static, Option<Arc<ShellSnapshotFile>>>>;
pub(crate) type ShellSnapshotCache =
    Arc<Mutex<HashMap<ShellSnapshotCacheKey, Arc<ShellSnapshotFile>>>>;

#[derive(Eq, Hash, PartialEq)]
pub(crate) struct ShellSnapshotCacheKey {
    cwd: AbsolutePathBuf,
    shell_path: PathBuf,
    allow_login_shell: bool,
    sandbox: String,
}

#[derive(Clone)]
pub(crate) struct TurnEnvironment {
    pub(crate) inherited_offline: bool,
    pub(crate) selection: TurnEnvironmentSelection,
    pub(crate) config_origin: EnvironmentConfigOrigin,
    pub(crate) attachment: Arc<EnvironmentAttachment>,
    /// Cached from the selected executor; `None` means it did not report one.
    pub(crate) user_home_dir: Option<PathUri>,
    /// Cached from the selected executor; `None` means it did not report them.
    pub(crate) temporary_directories: Option<Vec<PathUri>>,
    pub(crate) shell: Option<shell::Shell>,
    /// OS reported by the selected executor; `None` for legacy executors.
    pub(crate) executor_platform_os: Option<String>,
    pub(crate) shell_snapshot: ShellSnapshotTask,
    pub(crate) shell_snapshot_builder: Option<Box<ShellSnapshot>>,
    pub(crate) shell_snapshot_cache: ShellSnapshotCache,
    pub(crate) shell_snapshot_v2_supported: bool,
}

impl TurnEnvironment {
    #[cfg(test)]
    pub(crate) fn new(
        selection: TurnEnvironmentSelection,
        config_origin: EnvironmentConfigOrigin,
        environment: Arc<Environment>,
        shell: Option<shell::Shell>,
    ) -> Self {
        let (attachment, guard, _) =
            EnvironmentAttachment::new(&selection.environment_id, environment);
        // Standalone test snapshots have no thread selection to signal detach.
        guard.disarm();
        Self::from_attachment(selection, config_origin, attachment, shell)
    }

    pub(crate) fn from_attachment(
        selection: TurnEnvironmentSelection,
        config_origin: EnvironmentConfigOrigin,
        attachment: Arc<EnvironmentAttachment>,
        shell: Option<shell::Shell>,
    ) -> Self {
        debug_assert!(matches!(selection.config, EnvironmentConfigState::Ready(_)));
        Self {
            inherited_offline: false,
            selection,
            config_origin,
            attachment,
            user_home_dir: None,
            temporary_directories: None,
            shell,
            executor_platform_os: None,
            shell_snapshot: futures::future::ready(None).boxed().shared(),
            shell_snapshot_builder: None,
            shell_snapshot_cache: Arc::default(),
            shell_snapshot_v2_supported: false,
        }
    }

    pub(crate) fn environment(&self) -> &Arc<Environment> {
        &self.attachment.environment
    }

    pub(crate) fn config(&self) -> &EnvironmentConfig {
        let EnvironmentConfigState::Ready(config) = &self.selection.config else {
            unreachable!("ready turn environments always carry resolved configuration")
        };
        config
    }

    pub(crate) fn shell_environment_policy(&self) -> &ShellEnvironmentPolicy {
        &self.config().shell_environment_policy
    }

    #[cfg(test)]
    pub(crate) fn config_mut(&mut self) -> &mut EnvironmentConfig {
        let EnvironmentConfigState::Ready(config) = &mut self.selection.config else {
            unreachable!("ready turn environments always carry resolved configuration")
        };
        config
    }

    pub(crate) async fn shell_snapshot(
        &self,
        cwd: &AbsolutePathBuf,
        command: &[String],
        shell: &shell::Shell,
        config: &Config,
        sandbox: Option<ShellSnapshotSandbox>,
    ) -> Option<Arc<ShellSnapshotFile>> {
        let credential_broker_enabled = config
            .permissions
            .network
            .as_ref()
            .is_some_and(|spec| spec.enabled() && spec.credential_broker_enabled());
        let cwd_matches_selection = self.selection.cwd == PathUri::from_abs_path(cwd);
        if !config.features.enabled(Feature::ShellSnapshot)
            || (!cwd_matches_selection && !credential_broker_enabled)
            || command.len() < 3
            || !matches!(command[1].as_str(), "-lc" | "-c")
            || (command[1] == "-c" && !credential_broker_enabled)
        {
            return None;
        }
        if credential_broker_enabled {
            let sandbox = sandbox?;
            let use_login_shell = command[1] == "-lc";
            let shell_snapshot_builder = self.shell_snapshot_builder.as_ref()?;
            let key = ShellSnapshotCacheKey {
                cwd: cwd.clone(),
                shell_path: shell.shell_path.clone(),
                allow_login_shell: use_login_shell,
                sandbox: sandbox
                    .cache_key()
                    .inspect_err(|err| {
                        tracing::warn!("Failed to identify shell snapshot sandbox: {err:?}");
                    })
                    .ok()?,
            };
            if let Some(snapshot) = self
                .shell_snapshot_cache
                .lock()
                .await
                .get(&key)
                .filter(|snapshot| {
                    snapshot.path().as_path().is_file()
                        && snapshot.is_brokered_for(self.shell_environment_policy())
                })
                .cloned()
            {
                return Some(snapshot);
            }
            // Captures keep this command's cancellation token. Retry once if brokerage
            // changes during startup, without retrying failed or cancelled captures.
            for _ in 0..2 {
                let snapshot = shell_snapshot_builder
                    .as_ref()
                    .clone()
                    .build(
                        Arc::clone(self.environment()),
                        PathUri::from_abs_path(cwd),
                        Some(shell.clone()),
                        use_login_shell,
                        self.shell_environment_policy().clone(),
                        Some(sandbox.clone()),
                    )
                    .await?;
                if !snapshot.is_brokered_for(self.shell_environment_policy()) {
                    continue;
                }
                let mut snapshots = self.shell_snapshot_cache.lock().await;
                if snapshots.len() >= 32 && !snapshots.contains_key(&key) {
                    snapshots.clear();
                }
                snapshots.insert(key, Arc::clone(&snapshot));
                return Some(snapshot);
            }
            None
        } else {
            self.shell_snapshot.peek()?.clone().filter(|snapshot| {
                &snapshot.shell_environment_policy == self.shell_environment_policy()
            })
        }
    }

    pub(crate) fn cwd(&self) -> &PathUri {
        &self.selection.cwd
    }

    pub(crate) fn workspace_roots(&self) -> &[PathUri] {
        &self.config().workspace_roots
    }

    pub(crate) fn permission_profile(&self) -> &PermissionProfile {
        self.config().permission_profile.permission_profile()
    }

    pub(crate) fn executor_path_convention(&self) -> Option<PathConvention> {
        if let Some(os) = self.executor_platform_os.as_deref() {
            return Platform::from_platform_os(Some(os)).path_convention();
        }
        // Legacy executors report their shell path. A leading // can also be POSIX.
        let shell = LegacyAppPathString::from_path(&self.shell.as_ref()?.shell_path);
        if shell.as_str().starts_with('/') {
            return Some(PathConvention::Posix);
        }
        shell.infer_absolute_path_convention()
    }

    pub(crate) fn has_denied_reads(&self) -> bool {
        self.permission_profile()
            .file_system_sandbox_policy()
            .has_denied_read_restrictions_for_convention(self.executor_path_convention())
    }

    /// Borrows this snapshot's filesystem using its permissions and any additional grants.
    pub(crate) fn fs_accessor(
        &self,
        additional_permissions: Option<AdditionalPermissionProfile>,
    ) -> impl EnvironmentAccess + '_ {
        FileSystemEnvironmentAccessor::new(
            self.environment().filesystem_ref(),
            self.sandbox_context(additional_permissions),
        )
    }

    /// Sandbox context for this environment, including any additional permission grants.
    pub(crate) fn sandbox_context(
        &self,
        additional_permissions: Option<AdditionalPermissionProfile>,
    ) -> FileSystemSandboxContext {
        let config = self.config();
        // Grant-adjusted permissions take precedence over the environment's baseline;
        // paths and sandbox backend settings remain environment-owned.
        let permissions = effective_permission_profile(
            self.permission_profile(),
            additional_permissions.as_ref(),
        );
        FileSystemSandboxContext {
            sandbox_override: SandboxOverride::NoOverride,
            permissions,
            cwd: self.cwd().clone(),
            workspace_roots: self.workspace_roots().to_vec(),
            user_home_dir: self.user_home_dir.clone(),
            temporary_directories: self.temporary_directories.clone(),
            windows_sandbox_selection: executor_windows_sandbox_selection(
                config.windows_sandbox_type,
                config.windows_sandbox_level,
                self.cwd(),
            ),
            windows_sandbox_proxy_settings_mode: None,
            use_legacy_landlock: config.use_legacy_landlock,
        }
    }

    pub(crate) fn windows_sandbox_selection_for_turn_metadata(
        &self,
    ) -> codex_file_system::WindowsSandboxSelection {
        let config = self.config();
        if self.environment().is_remote() {
            executor_windows_sandbox_selection(
                config.windows_sandbox_type,
                config.windows_sandbox_level,
                self.cwd(),
            )
        } else {
            configured_windows_sandbox_selection(
                config.windows_sandbox_type,
                config.windows_sandbox_level,
                self.cwd(),
            )
        }
    }

    pub(crate) fn active_permission_profile(&self) -> Option<ActivePermissionProfile> {
        self.config().permission_profile.active_permission_profile()
    }

    pub(crate) fn permission_profile_with_workspace_roots(&self) -> PermissionProfile {
        self.permission_profile()
            .clone()
            .materialize_project_roots_with_path_uris(self.workspace_roots())
    }

    pub(crate) fn selection(&self) -> TurnEnvironmentSelection {
        self.config_origin
            .into_input_selection(self.selection.clone())
    }
}

impl std::fmt::Debug for TurnEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnEnvironment")
            .field("environment_id", &self.selection.environment_id)
            .field("environment", self.environment())
            .field("cwd", &self.selection.cwd)
            .field("workspace_roots", &self.config().workspace_roots)
            .field("user_home_dir", &self.user_home_dir)
            .field("temporary_directories", &self.temporary_directories)
            .field("shell", &self.shell)
            .field("executor_platform_os", &self.executor_platform_os)
            .field("config", self.config())
            .field("config_origin", &self.config_origin)
            .finish_non_exhaustive()
    }
}

/// Request options for one turn, separate from persistent thread settings.
#[derive(Default)]
pub(crate) struct NewTurnContextOptions {
    pub(crate) client_turn_id: Option<String>,
    pub(crate) direct_only_tool_namespaces: Option<Vec<String>>,
    pub(crate) final_output_json_schema: Option<Value>,
    pub(crate) prompt_cache_ttl: Option<crate::PromptCacheTtl>,
    pub(crate) cyber_access_program: Option<CyberAccessProgram>,
    pub(crate) daybreak_admission:
        Option<crate::agent::helper_daybreak::turn::DaybreakTurnAdmission>,
}

/// Unrecorded input shared with cleanup, even after the active task is detached.
#[derive(Clone)]
struct PendingInitialInput(Vec<TurnInput>);

/// The context needed for a single turn of the thread.
#[derive(Debug)]
pub struct TurnContext {
    pub(crate) sub_id: String,
    /// Last history append before admission. Steers and tool outputs receive later sequences.
    pub(crate) history_sequence_at_start: u64,
    pub(crate) client_turn_id: Option<String>,
    pub(crate) trace_id: Option<String>,
    /// Call state at turn creation; model requests use the `StepContext` snapshot.
    pub(crate) realtime_active: bool,
    pub(crate) code_mode_available: bool,
    /// Turn-scoped configuration. Read step-specific settings such as service tier and
    /// approvals reviewer from the corresponding `StepContext` instead.
    pub config: Arc<Config>,
    /// Thread defaults displaced by an explicit routing override for this turn.
    pub(crate) overridden_direct_only_tool_namespaces: Option<Vec<String>>,
    /// Preferences captured before token-budget defaults from the turn's initial model.
    pub(crate) configured_token_budget: Option<TokenBudgetConfig>,
    /// Captured once so later steps do not re-read config layers to detect user preferences.
    pub(crate) use_model_token_budget_defaults: bool,
    pub(crate) auth_manager: Option<Arc<AuthManager>>,
    /// Frozen settings used to construct this context. Legacy turn consumers
    /// keep this view even when later steps use different settings.
    pub(crate) initial_settings: Arc<ResolvedStepSettings>,
    /// Thread-owned plugin selection captured when this turn was admitted.
    pub(crate) disabled_plugin_ids: Vec<String>,
    pub(super) active_host_plugin_identities: Option<Vec<PluginIdentity>>,
    /// Settings for the next step. Environments are owned by `ThreadEnvironments`.
    /// Exposing the `ArcSwap` would let any caller with `&TurnContext` write without
    /// the active-turn lock. Use `publish_next_step_settings` with `&mut RunningTurn`.
    next_step_settings: ArcSwap<ResolvedStepSettings>,
    /// Turn-wide telemetry; model-attributed step work should use `StepContext::session_telemetry`.
    pub(crate) session_telemetry: SessionTelemetry,
    pub(crate) provider: SharedModelProvider,
    pub(crate) session_source: SessionSource,
    pub(crate) root_capabilities_restricted: bool,
    pub(crate) history_mode: ThreadHistoryMode,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) originator: String,
    /// Initial selection retained for legacy turn consumers. Step work uses StepContext.
    // TODO(sayan): Migrate remaining step consumers to their StepContext's environments.
    pub(crate) initial_environments: TurnEnvironmentSnapshot,
    /// The session's absolute working directory. All relative paths provided
    /// by the model as well as sandbox policies are resolved against this path
    /// instead of `std::env::current_dir()`.
    #[deprecated(note = "use the selected turn environment cwd instead")]
    pub(crate) cwd: AbsolutePathBuf,
    pub(crate) current_date: Option<String>,
    pub(crate) timezone: Option<String>,
    pub(crate) app_server_client_name: Option<String>,
    pub(crate) developer_instructions: Option<String>,
    pub(crate) multi_agent_version: MultiAgentVersion,
    pub(super) network: Option<NetworkProxy>,
    // TODO(anp): Reconcile this parallel turn snapshot with TurnEnvironment::sandbox_context
    // so owner-provided environment settings govern the remaining sandbox decisions.
    pub(crate) windows_sandbox_level: WindowsSandboxLevel,
    pub(crate) available_models: Vec<ModelPreset>,
    pub(crate) final_output_json_schema: Option<Value>,
    pub(crate) prompt_cache_ttl: Option<crate::PromptCacheTtl>,
    pub(crate) turn_metadata_state: Arc<TurnMetadataState>,
    pub(crate) extension_data: Arc<codex_extension_api::ExtensionData>,
    pub(crate) turn_timing_state: Arc<TurnTimingState>,
    pub(crate) terminal_error: Arc<Mutex<Option<ErrorEvent>>>,
    pub(super) retained_prompts: Arc<std::sync::OnceLock<crate::elicitation::Pause>>,
    /// Shares the session-owned store; session approvals remain live across turns.
    session_grants: Arc<StdMutex<HashMap<String, AdditionalPermissionProfile>>>,
    /// Retained by background cells so a later active turn cannot replace their grants.
    turn_grants: Arc<StdMutex<TurnGrants>>,
    pub(crate) server_model_warning_emitted: AtomicBool,
    pub(crate) model_verification_emitted: AtomicBool,
    /// Effective cyber treatment for this turn, including any child-agent inheritance.
    pub(crate) cyber_access_program: Option<CyberAccessProgram>,
}

/// Selects which preparation is needed when building a turn context.
#[derive(Debug)]
enum TurnContextBuildMode {
    /// Resolves and stores model/multi-agent metadata and performs normal skill discovery.
    /// Used for execution and initial context creation.
    Full,

    /// Prepares the model connection or reviewer without updating shared model/multi-agent metadata.
    /// Warm-ups use tool definitions and existing history, so they can skip host skill discovery.
    StartupPrewarm,

    /// Captures recording settings without updating shared model/multi-agent metadata
    /// or discovering skills. Must not initialize context or capture an execution step.
    InjectItems,
}

/// Publish under the active-turn lock without changing settings already captured by a step.
pub(super) fn publish_next_step_settings(
    running: &mut RunningTurn,
    settings: ResolvedStepSettings,
) {
    running
        .turn_context
        .next_step_settings
        .store(Arc::new(settings));
}

impl TurnContext {
    /// Model views share a turn store. Recovery gets a fresh store even if it
    /// reuses the public turn ID.
    pub(crate) fn same_execution(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.extension_data, &other.extension_data)
    }

    pub(crate) fn park_initial_input(&self, input: Vec<TurnInput>) {
        let previous = self.extension_data.insert(PendingInitialInput(input));
        debug_assert!(previous.is_none());
    }

    pub(crate) fn take_initial_input(&self) -> Option<Vec<TurnInput>> {
        self.extension_data
            .remove::<PendingInitialInput>()
            .map(|input| Arc::unwrap_or_clone(input).0)
    }

    /// Returns the resolved causal root for this admitted turn.
    pub(crate) fn root_turn_id(&self) -> String {
        self.turn_metadata_state
            .root_turn_id()
            .unwrap_or_else(|| self.sub_id.clone())
    }

    /// Builds a review turn with shared session grants and fresh turn-local state.
    pub(super) fn for_review(
        &self,
        sub_id: String,
        config: Arc<Config>,
        step_settings: Arc<ResolvedStepSettings>,
        available_models: Vec<ModelPreset>,
        turn_metadata_state: Arc<TurnMetadataState>,
    ) -> Self {
        let session_telemetry = step_settings.telemetry(&self.session_telemetry);
        let extension_data = Arc::new(codex_extension_api::ExtensionData::new(sub_id.clone()));
        extension_data.insert_arc(self.skills_snapshot());
        if let Some(discovery) = self.extension_data.get::<HostSkillDiscovery>() {
            extension_data.insert_arc(discovery);
        }

        Self {
            sub_id,
            history_sequence_at_start: self.history_sequence_at_start,
            client_turn_id: None,
            trace_id: current_span_trace_id(),
            realtime_active: self.realtime_active,
            code_mode_available: self.code_mode_available,
            overridden_direct_only_tool_namespaces: None,
            configured_token_budget: config.token_budget.clone(),
            use_model_token_budget_defaults: config.features.enabled(Feature::TokenBudget)
                && !has_explicit_settings(&config),
            config,
            auth_manager: self.auth_manager.clone(),
            initial_settings: Arc::clone(&step_settings),
            disabled_plugin_ids: self.disabled_plugin_ids.clone(),
            active_host_plugin_identities: None,
            next_step_settings: ArcSwap::from(step_settings),
            session_telemetry,
            provider: self.provider.clone(),
            session_source: self.session_source.clone(),
            root_capabilities_restricted: self.root_capabilities_restricted,
            history_mode: self.history_mode,
            parent_thread_id: self.parent_thread_id,
            originator: self.originator.clone(),
            initial_environments: self.initial_environments.clone(),
            available_models,
            current_date: self.current_date.clone(),
            timezone: self.timezone.clone(),
            app_server_client_name: self.app_server_client_name.clone(),
            developer_instructions: None,
            multi_agent_version: MultiAgentVersion::Disabled,
            network: self.network.clone(),
            windows_sandbox_level: self.windows_sandbox_level,
            #[allow(deprecated)]
            cwd: self.cwd.clone(),
            final_output_json_schema: None,
            prompt_cache_ttl: None,
            turn_metadata_state,
            extension_data,
            turn_timing_state: Arc::new(TurnTimingState::default()),
            terminal_error: Arc::new(Mutex::new(None)),
            retained_prompts: Arc::default(),
            session_grants: Arc::clone(&self.session_grants),
            turn_grants: Arc::default(),
            server_model_warning_emitted: AtomicBool::new(false),
            model_verification_emitted: AtomicBool::new(false),
            cyber_access_program: None,
        }
    }

    /// Returns current session and turn grants for this environment.
    #[expect(
        clippy::expect_used,
        reason = "poisoned grant state must not authorize further operations"
    )]
    pub(crate) fn granted_permissions(
        &self,
        environment_id: &str,
    ) -> Option<AdditionalPermissionProfile> {
        let session_grants = self
            .session_grants
            .lock()
            .expect("session permission grants lock poisoned")
            .get(environment_id)
            .cloned();
        let turn_grants = self
            .turn_grants
            .lock()
            .expect("turn permission grants lock poisoned")
            .granted_permissions_by_environment_id
            .get(environment_id)
            .cloned();
        merge_permission_profiles(session_grants.as_ref(), turn_grants.as_ref())
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned grant state must not authorize further operations"
    )]
    pub(crate) fn turn_skill_filesystem_grants(
        &self,
        environments: &TurnEnvironmentSnapshot,
    ) -> Option<codex_skills_extension::TurnSkillFilesystemGrants> {
        let grants = self
            .turn_grants
            .lock()
            .expect("turn permission grants lock poisoned");
        let environment_ids = environments
            .turn_environments()
            .map(|environment| &environment.selection.environment_id)
            .filter(|id| {
                grants
                    .granted_permissions_by_environment_id
                    .get(*id)
                    .and_then(|profile| profile.file_system.as_ref())
                    .is_some_and(|fs| !fs.is_empty())
            })
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        (!environment_ids.is_empty())
            .then_some(codex_skills_extension::TurnSkillFilesystemGrants { environment_ids })
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned grant state must not authorize further operations"
    )]
    pub(crate) fn record_granted_permissions(
        &self,
        environment_id: &str,
        permissions: AdditionalPermissionProfile,
        strict_auto_review: bool,
    ) {
        let mut grants = self
            .turn_grants
            .lock()
            .expect("turn permission grants lock poisoned");
        let granted_permissions = merge_permission_profiles(
            grants
                .granted_permissions_by_environment_id
                .get(environment_id),
            Some(&permissions),
        );
        if let Some(granted_permissions) = granted_permissions {
            grants
                .granted_permissions_by_environment_id
                .insert(environment_id.to_string(), granted_permissions);
        }
        grants.strict_auto_review_enabled |= strict_auto_review;
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned grant state must not authorize further operations"
    )]
    pub(crate) fn strict_auto_review_enabled(&self) -> bool {
        self.turn_grants
            .lock()
            .expect("turn permission grants lock poisoned")
            .strict_auto_review_enabled
    }

    pub(crate) fn attribution(&self) -> codex_history::TurnAttribution {
        codex_history::TurnAttribution {
            turn_id: self.sub_id.clone(),
            client_turn_id: self.client_turn_id.clone(),
            turn_trigger: self.turn_metadata_state.current_turn_trigger(),
            parent_turn_id: self.turn_metadata_state.parent_turn_id(),
            initiating_agent_path: self.turn_metadata_state.initiating_agent_path().cloned(),
            root_turn_id: self.turn_metadata_state.root_turn_id(),
        }
    }

    /// The noninteractive exec client cancels all elicitations.
    pub(crate) fn supports_elicitation(&self) -> bool {
        self.app_server_client_name.as_deref() != Some("codex_exec")
    }

    pub(super) fn next_step_settings(&self) -> Arc<ResolvedStepSettings> {
        self.next_step_settings.load_full()
    }

    #[cfg(test)]
    pub(super) fn set_next_step_settings_for_test(&self, settings: Arc<ResolvedStepSettings>) {
        self.next_step_settings.store(settings);
    }

    /// Captures current model metadata without preparing a step.
    pub(crate) fn capture_current_model_info(&self) -> Arc<CatalogModel> {
        Arc::clone(&self.next_step_settings.load().model_info)
    }

    /// Country captured when this turn was admitted. Subsequent steps capture their own settings.
    pub fn request_country(&self) -> &codex_protocol::RequestCountry {
        self.initial_settings.request_country()
    }

    /// Legacy: returns the frozen initial-turn model metadata.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn model_info(&self) -> &Arc<CatalogModel> {
        &self.initial_settings.model_info
    }

    /// Legacy: returns the frozen initial-turn reasoning-effort selection.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn reasoning_effort(&self) -> Option<&ReasoningEffortConfig> {
        self.initial_settings.reasoning_effort()
    }

    /// Legacy: returns the frozen initial-turn effective reasoning summary.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn reasoning_summary(&self) -> ReasoningSummaryConfig {
        self.initial_settings.reasoning_summary
    }

    /// Legacy: returns the frozen initial-turn collaboration mode kind.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn mode(&self) -> ModeKind {
        self.initial_settings.selected_collaboration_mode().mode
    }

    /// Legacy: returns the frozen initial-turn personality.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn personality(&self) -> Option<Personality> {
        self.initial_settings.personality()
    }

    pub(crate) fn skills_snapshot(&self) -> Arc<HostSkillsSnapshot> {
        let Some(snapshot) = self.extension_data.get::<HostSkillsSnapshot>() else {
            unreachable!("every turn has a host skills snapshot");
        };
        snapshot
    }

    /// Legacy: returns the frozen initial-turn collaboration mode with the resolved model slug.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn collaboration_mode(&self) -> CollaborationMode {
        self.initial_settings.effective_collaboration_mode()
    }

    /// Combines setup-time host identities with the first step's ready selected packages.
    /// Keeps the complete observation or marks it unknown; never truncates membership.
    pub(super) fn active_plugin_ids_for_telemetry(
        &self,
        selected: Option<&SelectedPluginSnapshot>,
    ) -> Option<Vec<String>> {
        const MAX_TELEMETRY_PLUGIN_IDS: usize = 512;
        const MAX_TELEMETRY_PLUGIN_ID_BYTES: usize = 128;

        let mut identities = self.active_host_plugin_identities.clone()?;
        // Selected catalogs preserve local package keys or canonical remote identities.
        if let Some(selected) = selected {
            identities.extend(
                selected
                    .plugins
                    .iter()
                    .map(|plugin| match &plugin.plugin_id {
                        codex_core_plugins::PluginIdentity::Local { plugin_id } => PluginIdentity {
                            plugin_id: plugin_id.clone(),
                            remote_plugin_id: None,
                        },
                        codex_core_plugins::PluginIdentity::Remote { remote_plugin_id } => {
                            PluginIdentity {
                                plugin_id: String::new(),
                                remote_plugin_id: Some(remote_plugin_id.clone()),
                            }
                        }
                    }),
            );
        }
        let mut ids = Vec::with_capacity(identities.len());
        for identity in identities {
            let id = match identity.remote_plugin_id {
                Some(remote_id) => {
                    if !codex_core_plugins::remote::is_valid_remote_plugin_id(&remote_id) {
                        return None;
                    }
                    remote_id
                }
                None => {
                    if codex_plugin::PluginId::parse(&identity.plugin_id).is_err() {
                        return None;
                    }
                    identity.plugin_id
                }
            };
            if id.len() > MAX_TELEMETRY_PLUGIN_ID_BYTES {
                return None;
            }
            ids.push(id);
        }
        ids.sort_unstable();
        ids.dedup();
        (ids.len() <= MAX_TELEMETRY_PLUGIN_IDS).then_some(ids)
    }

    pub(crate) fn plugin_attribution_for_command(
        &self,
        command: &[String],
        cwd: &AbsolutePathBuf,
    ) -> Option<PluginCommandAttribution> {
        self.extension_data
            .get::<TrustedPluginRoots>()?
            .resolve_attribution(command, cwd)
    }

    pub(crate) async fn plugin_attribution_for_executor_command(
        &self,
        command: &[String],
        cwd: &PathUri,
        file_system: &dyn ExecutorFileSystem,
    ) -> Option<PluginCommandAttribution> {
        self.extension_data
            .get::<TrustedPluginRoots>()?
            .resolve_executor_attribution(command, cwd, file_system, /*sandbox*/ None)
            .await
    }

    pub(crate) async fn plugin_attribution_for_remote_approval(
        &self,
        command: &[String],
        cwd: &PathUri,
        environment: &TurnEnvironment,
    ) -> Option<PluginCommandAttribution> {
        let roots = self.extension_data.get::<TrustedPluginRoots>()?;
        let fs = environment.environment().get_filesystem_without_reconnect();
        let grants = self.granted_permissions(&environment.selection.environment_id);
        let sandbox = environment.sandbox_context(grants);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            roots.resolve_executor_attribution(command, cwd, fs.as_ref(), Some(&sandbox)),
        )
        .await
        .ok()
        .flatten()
    }

    /// Legacy: returns the frozen initial-turn approval policy.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn approval_policy(&self) -> AskForApproval {
        self.config.permissions.approval_policy.value()
    }

    /// Legacy: returns the frozen initial-turn prefix-rule policy.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn allow_prefix_rules(&self) -> AllowPrefixRules {
        let ignore_rules = self
            .config
            .config_layer_stack
            .requirements_toml()
            .auto_review
            .as_ref()
            .and_then(|auto_review| auto_review.ignore_rules.as_ref())
            .is_some_and(|models| models.contains(&self.model_info().slug));
        if self.model_info().model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)
            || ignore_rules
        {
            AllowPrefixRules::IgnoreForCyberModel
        } else {
            AllowPrefixRules::Honor
        }
    }

    pub(crate) async fn plugin_metrics_operation_for_command(
        &self,
        command: &[String],
        cwd: &PathUri,
        environment: &Environment,
    ) -> Option<ResolvedPluginMetricsOperation> {
        let trusted_roots = self.extension_data.get::<TrustedPluginRoots>()?;
        if environment.is_remote() {
            trusted_roots
                .resolve_metrics_operation_in_filesystem(
                    command,
                    cwd,
                    environment.get_filesystem().as_ref(),
                )
                .await
        } else {
            trusted_roots.resolve_metrics_operation(command, &cwd.to_abs_path().ok()?)
        }
    }

    /// Returns the thread's permissions unless its sole selected environment is ready.
    pub(crate) fn permission_profile(&self) -> PermissionProfile {
        self.initial_environments
            .permission_profile_or_else(|| self.config.permissions.effective_permission_profile())
    }

    /// Uses this selection's permissions, or the turn's thread defaults for these folders.
    pub(crate) fn permission_profile_for_environments(
        &self,
        environments: &TurnEnvironmentSnapshot,
    ) -> PermissionProfile {
        environments.permission_profile_or_else(|| {
            self.config
                .permissions
                .permission_profile()
                .clone()
                .materialize_project_roots_with_path_uris(
                    environments.default_workspace_root_uris(),
                )
        })
    }

    /// A turn captures the controller proxy, but execution eligibility belongs to the target.
    pub(crate) fn network_for(&self, profile: &PermissionProfile) -> Option<&NetworkProxy> {
        self.network
            .as_ref()
            .filter(|_| Session::managed_network_proxy_active_for_permission_profile(profile))
    }

    pub(crate) fn network_sandbox_policy(&self) -> NetworkSandboxPolicy {
        self.permission_profile().network_sandbox_policy()
    }

    /// Legacy: returns the frozen initial-turn reasoning effort, including the initial model default.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn effective_reasoning_effort(&self) -> Option<ReasoningEffortConfig> {
        self.initial_settings.effective_reasoning_effort()
    }

    /// Legacy: returns the frozen initial-turn reasoning-effort label for tracing.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn effective_reasoning_effort_for_tracing(&self) -> String {
        self.effective_reasoning_effort()
            .map(|effort| effort.to_string())
            .unwrap_or_else(|| "default".to_string())
    }

    /// Legacy: returns the frozen initial-turn model context window.
    /// Step-scoped consumers should use their captured `StepContext::settings`.
    pub(crate) fn model_context_window(&self) -> Option<i64> {
        self.model_info().usable_context_window()
    }

    pub(crate) fn apps_enabled(&self) -> bool {
        let uses_codex_backend = self
            .auth_manager
            .as_deref()
            .is_some_and(AuthManager::current_auth_uses_codex_backend);
        self.config
            .features
            .apps_enabled_for_auth(uses_codex_backend)
            && self.config.orchestrator_mcp_enabled
    }

    pub(crate) async fn with_model(
        &self,
        model: String,
        models_manager: &SharedModelsManager,
    ) -> Self {
        let mut config = (*self.config).clone();
        config.model = Some(model.clone());
        let model_info = models_manager
            .get_model_info(model.as_str(), &config.to_models_manager_config())
            .await;
        let supported_reasoning_levels = model_info
            .supported_reasoning_levels
            .iter()
            .map(|preset| preset.effort.clone())
            .collect::<Vec<_>>();
        let reasoning_effort = if let Some(current_reasoning_effort) = self.reasoning_effort() {
            if supported_reasoning_levels.contains(current_reasoning_effort) {
                Some(current_reasoning_effort.clone())
            } else {
                supported_reasoning_levels
                    .get(supported_reasoning_levels.len().saturating_sub(1) / 2)
                    .cloned()
                    .or_else(|| model_info.default_reasoning_level.clone())
            }
        } else {
            supported_reasoning_levels
                .get(supported_reasoning_levels.len().saturating_sub(1) / 2)
                .cloned()
                .or_else(|| model_info.default_reasoning_level.clone())
        };
        config.model_reasoning_effort = reasoning_effort.clone();

        let available_models = models_manager
            .list_models(
                RefreshStrategy::OnlineIfUncached,
                config.http_client_factory(),
            )
            .await;
        let model_info = Arc::new(model_info);
        let mut selected = self.initial_settings.selected().clone();
        selected.collaboration_mode = selected.collaboration_mode.with_updates(
            Some(model),
            Some(reasoning_effort),
            /*developer_instructions*/ None,
        );
        let step_settings = Arc::new(ResolvedStepSettings::new(
            Arc::new(selected),
            model_info,
            &config.features,
        ));
        config.service_tier = step_settings.service_tier.clone();
        let session_telemetry = step_settings.telemetry(&self.session_telemetry);

        Self {
            sub_id: self.sub_id.clone(),
            history_sequence_at_start: self.history_sequence_at_start,
            client_turn_id: self.client_turn_id.clone(),
            trace_id: self.trace_id.clone(),
            realtime_active: self.realtime_active,
            code_mode_available: self.code_mode_available,
            config: Arc::new(config),
            overridden_direct_only_tool_namespaces: self
                .overridden_direct_only_tool_namespaces
                .clone(),
            configured_token_budget: self.configured_token_budget.clone(),
            use_model_token_budget_defaults: self.use_model_token_budget_defaults,
            auth_manager: self.auth_manager.clone(),
            initial_settings: Arc::clone(&step_settings),
            disabled_plugin_ids: self.disabled_plugin_ids.clone(),
            active_host_plugin_identities: self.active_host_plugin_identities.clone(),
            next_step_settings: ArcSwap::from(step_settings),
            session_telemetry,
            provider: self.provider.clone(),
            session_source: self.session_source.clone(),
            root_capabilities_restricted: self.root_capabilities_restricted,
            history_mode: self.history_mode,
            parent_thread_id: self.parent_thread_id,
            originator: self.originator.clone(),
            initial_environments: self.initial_environments.clone(),
            #[allow(deprecated)]
            cwd: self.cwd.clone(),
            current_date: self.current_date.clone(),
            timezone: self.timezone.clone(),
            app_server_client_name: self.app_server_client_name.clone(),
            developer_instructions: self.developer_instructions.clone(),
            multi_agent_version: self.multi_agent_version,
            network: self.network.clone(),
            windows_sandbox_level: self.windows_sandbox_level,
            available_models,
            final_output_json_schema: self.final_output_json_schema.clone(),
            prompt_cache_ttl: self.prompt_cache_ttl,
            turn_metadata_state: self.turn_metadata_state.clone(),
            extension_data: Arc::clone(&self.extension_data),
            turn_timing_state: Arc::clone(&self.turn_timing_state),
            terminal_error: Arc::clone(&self.terminal_error),
            retained_prompts: Arc::clone(&self.retained_prompts),
            session_grants: Arc::clone(&self.session_grants),
            turn_grants: Arc::clone(&self.turn_grants),
            server_model_warning_emitted: AtomicBool::new(
                self.server_model_warning_emitted.load(Ordering::Relaxed),
            ),
            model_verification_emitted: AtomicBool::new(
                self.model_verification_emitted.load(Ordering::Relaxed),
            ),
            cyber_access_program: self.cyber_access_program,
        }
    }

    pub(super) fn context_item_with_mode(
        &self,
        collaboration_mode: Option<CollaborationMode>,
    ) -> TurnContextItem {
        #[allow(deprecated)]
        let cwd = self.cwd.clone();
        TurnContextItem {
            turn_id: Some(self.sub_id.clone()),
            root_turn_id: self.turn_metadata_state.root_turn_id(),
            direct_only_tool_namespaces: self
                .overridden_direct_only_tool_namespaces
                .as_ref()
                .map(|_| self.config.code_mode.direct_only_tool_namespaces.clone()),
            disabled_plugin_ids: Some(self.disabled_plugin_ids.clone()),
            cwd,
            approval_policy: self.approval_policy(),
            approvals_reviewer: Some(self.config.approvals_reviewer),
            permission_profile: self.permission_profile(),
            active_permission_profile: self
                .initial_environments
                .resolve_env(/*target*/ None)
                .map_or_else(
                    |_| self.config.permissions.active_permission_profile(),
                    TurnEnvironment::active_permission_profile,
                ),
            model: self.model_info().slug.clone(),
            comp_hash: self.model_info().comp_hash.clone(),
            collaboration_mode,
            multi_agent_version: Some(self.multi_agent_version),
            realtime_active: Some(self.realtime_active),
            cyber_access_program: self.cyber_access_program,
            effort: self.reasoning_effort().cloned(),
            summary: Some(ReasoningSummaryConfig::None),
        }
    }
}

/// Grants and their review requirement share a lock so readers cannot see a new grant before
/// its strict-review requirement.
#[derive(Debug, Default)]
struct TurnGrants {
    granted_permissions_by_environment_id: HashMap<String, AdditionalPermissionProfile>,
    strict_auto_review_enabled: bool,
}

fn local_time_context() -> (String, String) {
    match iana_time_zone::get_timezone() {
        Ok(timezone) => (Local::now().format("%Y-%m-%d").to_string(), timezone),
        Err(_) => (
            Utc::now().format("%Y-%m-%d").to_string(),
            "Etc/UTC".to_string(),
        ),
    }
}

impl Session {
    /// Don't expand the number of mutated arguments on config. We are in the process of getting rid of it.
    pub(crate) fn build_per_turn_config(
        session_configuration: &SessionConfiguration,
        local_environment: Option<&TurnEnvironmentSelection>,
    ) -> Config {
        // todo(aibrahim): store this state somewhere else so we don't need to mut config
        let config = session_configuration.original_config_do_not_use.clone();
        let mut per_turn_config = (*config).clone();
        // Config is consumed by host plugins and MCP processes. Executor paths and
        // permissions remain on their captured environment attachments.
        per_turn_config.cwd = local_environment
            .and_then(|environment| environment.cwd.to_abs_path().ok())
            .unwrap_or_else(|| session_configuration.cwd().clone());
        let workspace_roots = local_environment.map_or_else(
            || session_configuration.runtime_workspace_roots.clone(),
            |environment| {
                environment
                    .workspace_roots
                    .iter()
                    .filter_map(|root| root.to_abs_path().ok())
                    .collect()
            },
        );
        per_turn_config.permissions.approval_policy =
            session_configuration.step_settings.approval_policy.clone();
        per_turn_config.workspace_roots = workspace_roots.clone();
        per_turn_config
            .permissions
            .set_workspace_roots(workspace_roots);
        per_turn_config.model_reasoning_effort = session_configuration
            .step_settings
            .collaboration_mode
            .reasoning_effort();
        per_turn_config.model_reasoning_summary =
            session_configuration.step_settings.reasoning_summary;
        per_turn_config.service_tier = session_configuration.step_settings.service_tier.clone();
        per_turn_config.personality = session_configuration.step_settings.personality;
        per_turn_config.approvals_reviewer = session_configuration.step_settings.approvals_reviewer;
        session_configuration
            .apply_permission_profile_to_permissions(&mut per_turn_config.permissions);
        Self::apply_effective_web_search_mode(session_configuration, &mut per_turn_config);
        per_turn_config.features = config.features.clone();
        per_turn_config
    }

    pub(super) fn apply_effective_web_search_mode(
        session_configuration: &SessionConfiguration,
        config: &mut Config,
    ) {
        let resolved_web_search_mode = resolve_web_search_mode_for_turn(
            &config.web_search_mode,
            config.web_search_mode_was_explicit,
            session_configuration
                .permission_profile_state
                .permission_profile(),
            session_configuration.provider.capabilities(),
        );
        if let Err(err) = config.web_search_mode.set(resolved_web_search_mode) {
            let fallback_value = config.web_search_mode.value();
            tracing::warn!(
                error = %err,
                ?resolved_web_search_mode,
                ?fallback_value,
                "resolved web_search_mode is disallowed by requirements; keeping constrained value"
            );
        }
    }

    pub(crate) fn build_effective_session_config(
        session_configuration: &SessionConfiguration,
    ) -> Config {
        let mut config = Self::build_per_turn_config(
            session_configuration,
            session_configuration
                .environments
                .iter()
                .find(|environment| {
                    environment.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID
                        && !matches!(environment.config, EnvironmentConfigState::Failed(_))
                }),
        );
        config.model = Some(
            session_configuration
                .step_settings
                .collaboration_mode
                .model()
                .to_string(),
        );
        config
    }

    #[allow(clippy::too_many_arguments)]
    #[instrument(name = "turn_context.make", level = "trace", skip_all)]
    pub(crate) fn make_turn_context(
        &self,
        thread_id: ThreadId,
        session_id: SessionId,
        session_grants: Arc<StdMutex<HashMap<String, AdditionalPermissionProfile>>>,
        auth_manager: Option<Arc<AuthManager>>,
        session_telemetry: &SessionTelemetry,
        provider: SharedModelProvider,
        session_configuration: &SessionConfiguration,
        multi_agent_version: MultiAgentVersion,
        per_turn_config: Config,
        step_settings: Arc<ResolvedStepSettings>,
        models_manager: &SharedModelsManager,
        network: Option<NetworkProxy>,
        environments: TurnEnvironmentSnapshot,
        cwd: AbsolutePathBuf,
        sub_id: String,
        skills_snapshot: HostSkillsSnapshot,
    ) -> TurnContext {
        let model_info = &step_settings.model_info;
        let session_telemetry_for_context = step_settings
            .telemetry(session_telemetry)
            .with_app_server_client(
                session_configuration.app_server_client_name.clone(),
                session_configuration.app_server_client_version.clone(),
            );
        let session_source = session_configuration.session_source.clone();
        let available_models = models_manager.try_list_models().unwrap_or_default();

        let mut per_turn_config = per_turn_config;
        if let Some(budget) = super::token_budget::model_defaults(&per_turn_config, model_info) {
            super::token_budget::apply_model_defaults(&mut per_turn_config, budget);
        }
        let use_model_token_budget_defaults = self.isolation != SessionIsolation::Explicit
            && per_turn_config.features.enabled(Feature::TokenBudget)
            && per_turn_config.tool_registry.notes.enabled != Some(false)
            && !has_explicit_settings(&per_turn_config);
        let mut configured_token_budget = per_turn_config.token_budget.take();
        // Both the config layers and the model catalog can supply instruction text.
        if self.isolation == SessionIsolation::Explicit
            && let Some(budget) = &mut configured_token_budget
        {
            budget.guidance_message = None;
            budget.reminder_message_template =
                TokenBudgetConfig::default().reminder_message_template;
            budget.auto_compact_fallback_prompt = None;
            budget.auto_compact_fallback_buffer_tokens = None;
        }
        per_turn_config.token_budget = resolve_token_budget(
            configured_token_budget.as_ref(),
            use_model_token_budget_defaults,
            model_info,
        );
        let persistent = per_turn_config
            .features
            .persistent_execution_enabled(step_settings.reasoning_effort());
        let cost_defaults = per_turn_config.current_time_reminder.is_none()
            && per_turn_config.rollout_budget.is_none()
            && !session_configuration.root_capabilities_restricted
            && super::time_reminder::persistent_cost_budget(&step_settings).is_some();
        if persistent || cost_defaults {
            super::time_reminder::apply_persistent_defaults(&mut per_turn_config);
        }
        per_turn_config.service_tier = step_settings.service_tier.clone();
        let permission_profile = environments.permission_profile_or_else(|| {
            per_turn_config.permissions.effective_permission_profile()
        });
        let auto_review_enabled = crate::guardian::routes_approval_policy_to_guardian(
            per_turn_config.permissions.approval_policy.value(),
            per_turn_config.approvals_reviewer,
        );
        // TODO(anp): Record the Windows sandbox selection for each environment in turn metadata.
        let windows_sandbox_selection = environments
            .resolve_env(/*target*/ None)
            .map(TurnEnvironment::windows_sandbox_selection_for_turn_metadata)
            .unwrap_or_else(|_| {
                configured_windows_sandbox_selection(
                    session_configuration.windows_sandbox_type,
                    session_configuration.windows_sandbox_level,
                    &PathUri::from_abs_path(&cwd),
                )
            });
        let per_turn_config = Arc::new(per_turn_config);
        let turn_metadata_state = Arc::new(TurnMetadataState::new(
            session_id.to_string(),
            thread_id.to_string(),
            session_configuration.forked_from_thread_id,
            session_configuration.parent_thread_id,
            &session_configuration.session_source,
            session_configuration.thread_source.clone(),
            sub_id.clone(),
            cwd.clone(),
            &permission_profile,
            windows_sandbox_selection,
            network.is_some()
                && Self::managed_network_proxy_active_for_permission_profile(&permission_profile),
            auto_review_enabled,
            model_info,
        ));
        turn_metadata_state
            .set_responses_api_metadata(per_turn_config.responses_api_metadata.clone());
        let (current_date, timezone) = local_time_context();
        let extension_data = Arc::new(codex_extension_api::ExtensionData::new_with_init(
            sub_id.clone(),
            session_configuration.turn_extension_init.clone(),
        ));
        extension_data.insert(skills_snapshot);
        if cost_defaults {
            extension_data.insert(super::time_reminder::DefaultCostCadence);
        }
        TurnContext {
            sub_id,
            history_sequence_at_start: 0,
            client_turn_id: None,
            trace_id: current_span_trace_id(),
            realtime_active: false,
            code_mode_available: true,
            config: per_turn_config,
            overridden_direct_only_tool_namespaces: None,
            configured_token_budget,
            use_model_token_budget_defaults,
            auth_manager,
            initial_settings: Arc::clone(&step_settings),
            disabled_plugin_ids: session_configuration.disabled_plugin_ids.clone(),
            active_host_plugin_identities: None,
            next_step_settings: ArcSwap::from(step_settings),
            session_telemetry: session_telemetry_for_context,
            provider,
            session_source,
            root_capabilities_restricted: session_configuration.root_capabilities_restricted,
            history_mode: session_configuration.history_mode,
            parent_thread_id: session_configuration.parent_thread_id,
            originator: session_configuration.originator.clone(),
            initial_environments: environments,
            #[allow(deprecated)]
            cwd,
            current_date: Some(current_date),
            timezone: Some(timezone),
            app_server_client_name: session_configuration.app_server_client_name.clone(),
            developer_instructions: session_configuration.developer_instructions.clone(),
            multi_agent_version,
            network,
            windows_sandbox_level: session_configuration.windows_sandbox_level,
            available_models,
            final_output_json_schema: None,
            prompt_cache_ttl: None,
            turn_metadata_state,
            extension_data,
            turn_timing_state: Arc::new(TurnTimingState::default()),
            terminal_error: Arc::new(Mutex::new(None)),
            retained_prompts: Arc::default(),
            session_grants,
            turn_grants: Arc::default(),
            server_model_warning_emitted: AtomicBool::new(false),
            model_verification_emitted: AtomicBool::new(false),
            cyber_access_program: None,
        }
    }

    pub(crate) async fn new_turn_with_sub_id(
        &self,
        sub_id: String,
        updates: SessionSettingsUpdate,
        options: NewTurnContextOptions,
    ) -> CodexResult<(Arc<TurnContext>, ThreadSettingsSnapshot)> {
        let Some((turn_context, snapshot)) = self
            .new_turn_with_sub_id_if(sub_id, updates, options, |_, _| true)
            .await?
        else {
            unreachable!("unconditional turn construction must accept valid settings");
        };
        Ok((turn_context, snapshot))
    }

    /// Commits accepted settings atomically, then constructs the turn without holding
    /// the state lock. The caller owns admission policy.
    ///
    /// `should_start` runs under the state lock against the current and validated
    /// proposed configurations. It must be fast and side-effect-free, and must not
    /// block, acquire other locks, or call back into `Session`.
    pub(super) async fn new_turn_with_sub_id_if(
        &self,
        sub_id: String,
        updates: SessionSettingsUpdate,
        options: NewTurnContextOptions,
        should_start: impl FnOnce(&SessionConfiguration, &SessionConfiguration) -> bool + Send,
    ) -> CodexResult<Option<(Arc<TurnContext>, ThreadSettingsSnapshot)>> {
        let refresh_client = {
            let state = self.state.lock().await;
            let configuration = &state.session_configuration;
            (!crate::guardian::is_basic_session_source(&configuration.session_source))
                .then(|| Self::build_effective_session_config(configuration).http_client_factory())
        };
        // An auth refresh may change allowed settings; finish it before capturing this turn.
        if let Some(http_client_factory) = refresh_client {
            self.services
                .models_manager
                .refresh_after_auth_change(http_client_factory)
                .await;
        }
        let service_tier_for_turn = updates.service_tier_for_turn.clone();
        let commit = match self.update_settings_if(updates, should_start).await {
            Ok(Some(commit)) => commit,
            Ok(None) => return Ok(None),
            Err(error) => {
                let message = CodexErr::InvalidRequest(error.to_string()).to_string();
                self.send_event_raw(Event {
                    id: sub_id,
                    msg: EventMsg::Error(ErrorEvent {
                        misalignment: None,
                        message: message.clone(),
                        codex_error_info: Some(CodexErrorInfo::BadRequest),
                    }),
                })
                .await;
                return Err(CodexErr::InvalidRequest(message));
            }
        };
        let mut configuration = commit.configuration;
        // Apply the override only to the turn's copy, after persisting thread settings.
        if let Some(service_tier) = service_tier_for_turn {
            Arc::make_mut(&mut configuration.step_settings).service_tier = Some(service_tier);
        }
        let turn_environments = self.activate_turn_environments(&configuration).await;
        let turn_context = self
            .new_turn_from_configuration(sub_id, configuration, turn_environments, options)
            .await;
        Ok(Some((turn_context, commit.snapshot)))
    }

    /// Builds a context from the caller's chosen settings and environments without starting work.
    async fn new_turn_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        turn_environments: TurnEnvironmentSnapshot,
        options: NewTurnContextOptions,
    ) -> Arc<TurnContext> {
        // Keep context construction out of the enclosing turn and history futures.
        Box::pin(self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            turn_environments,
            options,
            TurnContextBuildMode::Full,
            self.git_enrichment_policy,
        ))
        .await
    }

    async fn new_startup_prewarm_turn_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
    ) -> Arc<TurnContext> {
        let turn_environments = self.services.turn_environments.snapshot().await;
        Box::pin(self.new_turn_context_from_configuration(
            sub_id,
            session_configuration,
            turn_environments,
            NewTurnContextOptions::default(),
            TurnContextBuildMode::StartupPrewarm,
            GitEnrichmentPolicy::Skip,
        ))
        .await
    }

    #[instrument(name = "turn_context.build", level = "trace", skip_all, fields(?build_mode))]
    #[expect(
        clippy::expect_used,
        reason = "poisoned session grants must not authorize discovery"
    )]
    async fn new_turn_context_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        turn_environments: TurnEnvironmentSnapshot,
        options: NewTurnContextOptions,
        build_mode: TurnContextBuildMode,
        git_enrichment_policy: GitEnrichmentPolicy,
    ) -> Arc<TurnContext> {
        let default_turn_environment = turn_environments.resolve_env(/*target*/ None).ok();
        let mut per_turn_config = Self::build_per_turn_config(
            &session_configuration,
            turn_environments.local_selection(),
        );
        let overridden_direct_only_tool_namespaces =
            options.direct_only_tool_namespaces.map(|namespaces| {
                std::mem::replace(
                    &mut per_turn_config.code_mode.direct_only_tool_namespaces,
                    namespaces,
                )
            });
        // Legacy turn consumers still refer to the default executor's repository.
        let cwd = default_turn_environment
            .and_then(|environment| environment.cwd().to_abs_path().ok())
            .unwrap_or_else(|| session_configuration.cwd().clone());
        // TODO(anp): Collect Git metadata for each selected repository.
        let git_enrichment_cwd = if git_enrichment_policy == GitEnrichmentPolicy::Fresh {
            turn_environments.single_local_environment_cwd()
        } else {
            None
        };
        let model_info = session_configuration
            .step_settings
            .resolve_model_info(
                self.services.models_manager.as_ref(),
                &session_configuration.model_info_overrides,
            )
            .await;
        let full_context = matches!(build_mode, TurnContextBuildMode::Full);
        if full_context {
            // Only execution and initial context creation publish model metadata.
            self.services
                .thread_extension_data
                .insert_arc(Arc::clone(&model_info.model));
        }
        let multi_agent_version = if self.isolation == SessionIsolation::Explicit {
            MultiAgentVersion::Disabled
        } else if full_context {
            self.resolve_multi_agent_version_for_model(&model_info, &per_turn_config)
        } else {
            per_turn_config.multi_agent_version_for_model(
                self.multi_agent_version()
                    .or(model_info.multi_agent_version),
            )
        };
        let plugins_input = per_turn_config.plugins_config_input().with_skill_catalog(
            (per_turn_config.include_skill_instructions
                && per_turn_config.uses_grouped_skill_catalog(&model_info))
            .then(|| per_turn_config.cwd.clone()),
        );
        let plugin_outcome = self
            .services
            .plugins_manager
            .plugins_for_config(&plugins_input)
            .await
            .without_plugins(&session_configuration.disabled_plugin_ids);
        let trusted_plugin_roots = TrustedPluginRoots::from_plugin_load_outcome(
            &plugin_outcome,
            per_turn_config.codex_home.as_path(),
        );
        let skill_discovery = if !full_context
            || self.isolation == SessionIsolation::Explicit
            || crate::guardian::is_basic_session_source(&session_configuration.session_source)
            || (per_turn_config
                .features
                .enabled(Feature::SkipHostSkillDiscovery)
                && !self.services.extensions.requires_host_skill_discovery())
        {
            // Executor and orchestrator catalogs are supplied independently of host skills.
            None
        } else {
            let effective_skill_roots = plugin_outcome.effective_plugin_skill_roots();
            let (skills_input, fs) = crate::skills::skills_load_input_for_environments(
                &per_turn_config,
                &self.services.plugins_manager,
                effective_skill_roots,
                &turn_environments,
            );
            let access = fs.map(|environment| {
                let grants = self
                    .services
                    .granted_permissions_by_environment_id
                    .lock()
                    .expect("session permission grants lock poisoned")
                    .get(&environment.selection.environment_id)
                    .cloned();
                environment.fs_accessor(grants)
            });
            let snapshot = self
                .services
                .skills_service
                .snapshot_for_config_on_executor(
                    &skills_input,
                    fs.zip(access.as_ref()).map(|(environment, access)| {
                        (
                            environment.environment().filesystem_ref(),
                            access as &dyn EnvironmentAccess,
                        )
                    }),
                )
                .await;
            let repository = fs
                .zip(access.as_ref())
                .map(|(environment, access)| (environment.cwd().clone(), access.cache_key()));
            Some(HostSkillDiscovery {
                input: Arc::new(skills_input),
                repository,
                snapshot: Arc::new(snapshot),
            })
        };
        // Consecutive turns with unchanged metadata share a selection. A live switch
        // creates a new selection even when returning to a previously used model.
        let model_info = self
            .services
            .thread_extension_data
            .get::<CatalogModel>()
            .filter(|selected| **selected == model_info)
            .unwrap_or_else(|| Arc::new(model_info));
        let step_settings = Arc::new(ResolvedStepSettings::new(
            Arc::clone(&session_configuration.step_settings),
            model_info,
            &self.features,
        ));
        let mut turn_context: TurnContext = self.make_turn_context(
            self.thread_id(),
            self.session_id(),
            Arc::clone(&self.services.granted_permissions_by_environment_id),
            Some(Arc::clone(&self.services.auth_manager)),
            &self.services.session_telemetry,
            session_configuration.provider.clone(),
            &session_configuration,
            multi_agent_version,
            per_turn_config,
            step_settings,
            &self.services.models_manager,
            self.services
                .network_proxy
                .load_full()
                .map(|started_proxy| started_proxy.proxy()),
            turn_environments,
            cwd,
            sub_id,
            skill_discovery
                .as_ref()
                .map(|discovery| discovery.snapshot.as_ref().clone())
                .unwrap_or_else(|| HostSkillsSnapshot::new(Arc::new(SkillLoadOutcome::default()))),
        );
        if let Some(discovery) = skill_discovery {
            turn_context.extension_data.insert(discovery);
        }
        turn_context.overridden_direct_only_tool_namespaces =
            overridden_direct_only_tool_namespaces;
        turn_context.code_mode_available = self.services.code_mode_service.is_available();
        turn_context.extension_data.insert(trusted_plugin_roots);
        if !plugin_outcome.skill_catalog.plugins.is_empty() {
            turn_context
                .extension_data
                .insert_arc(Arc::clone(&plugin_outcome.skill_catalog));
        }
        turn_context.active_host_plugin_identities = Some(
            plugin_outcome
                .plugins()
                .iter()
                .filter(|plugin| plugin.is_active())
                .map(|plugin| PluginIdentity {
                    plugin_id: plugin.config_name.clone(),
                    remote_plugin_id: plugin.remote_plugin_id.clone(),
                })
                .collect(),
        );
        turn_context.realtime_active = self.conversation.running_state().await.is_some();
        turn_context.history_sequence_at_start = self.state.lock().await.history.input_sequence();

        turn_context.client_turn_id = options.client_turn_id;
        turn_context.final_output_json_schema = options.final_output_json_schema;
        turn_context.prompt_cache_ttl = options.prompt_cache_ttl;
        turn_context.cyber_access_program =
            cyber_access_program::for_provider(&turn_context.config, options.cyber_access_program);
        if let Some(program) = ContinuationCyberAccessProgram::capture(&turn_context) {
            turn_context.extension_data.insert(program);
        }
        if let Some(admission) = options.daybreak_admission {
            admission.capture_intent(self, &mut turn_context).await;
        }
        // Tool observers retain this turn's selection even after a later turn starts.
        if let Some(program) = turn_context.cyber_access_program {
            turn_context.extension_data.insert(program);
        }
        // Model, plugin, skill, and helper setup may change repository state.
        // Read refs after setup; status waits until the turn is admitted.
        if let Some(cwd) = git_enrichment_cwd {
            turn_context
                .turn_metadata_state
                .set_git_enrichment(TurnGitEnrichment::start(
                    cwd,
                    Arc::clone(&self.services.git_root_discovery),
                ));
        }
        Arc::new(turn_context)
    }

    pub(crate) async fn maybe_emit_model_warnings_for_turn(&self, tc: &TurnContext) {
        if tc.model_info().origin == ModelOrigin::Synthetic {
            self.send_event(
                tc,
                EventMsg::Warning(WarningEvent {
                    message: format!(
                        "Model metadata for `{}` not found. Defaulting to fallback metadata; this can degrade performance and cause issues.",
                        tc.model_info().slug
                    ),
                }),
            )
            .await;
        }

        if !tc.code_mode_available
            && matches!(
                crate::tools::requested_tool_mode(tc, tc.model_info()),
                codex_protocol::openai_models::ToolMode::CodeMode
                    | codex_protocol::openai_models::ToolMode::CodeModeOnly
            )
            && let Some(message) = self
                .services
                .code_mode_service
                .take_unavailable_warning(crate::tools::effective_tool_mode(tc, tc.model_info()))
        {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }

        if let Some(message) =
            unsupported_code_mode_warning(tc.model_info(), tc.config.features.get())
        {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }
    }

    /// Builds a context without starting work or changing the current environments.
    pub(crate) async fn new_default_turn(&self) -> Arc<TurnContext> {
        self.new_default_turn_for(TurnContextBuildMode::Full).await
    }

    /// Captures current recording settings without discovering skills.
    /// This context must not be used to capture or execute a step.
    pub(crate) async fn new_inject_items_context(&self) -> Arc<TurnContext> {
        self.new_default_turn_for(TurnContextBuildMode::InjectItems)
            .await
    }

    async fn new_default_turn_for(&self, build_mode: TurnContextBuildMode) -> Arc<TurnContext> {
        let session_configuration = self.default_turn_configuration().await;
        let turn_environments = self.services.turn_environments.snapshot().await;
        Box::pin(self.new_turn_context_from_configuration(
            self.next_internal_sub_id(),
            session_configuration,
            turn_environments,
            NewTurnContextOptions::default(),
            build_mode,
            // Replay, history injection and shutdown never submit this context to the model.
            GitEnrichmentPolicy::Skip,
        ))
        .await
    }

    /// Prepares new work on the saved environments; context-only callers keep the current ones.
    pub(crate) async fn new_turn_with_default_settings(
        &self,
        sub_id: String,
        options: NewTurnContextOptions,
    ) -> Arc<TurnContext> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_turn_with_configuration(sub_id, session_configuration, options)
            .await
    }

    /// Builds new work from the exact configuration selected by turn admission.
    pub(crate) async fn new_turn_with_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        options: NewTurnContextOptions,
    ) -> Arc<TurnContext> {
        let turn_environments = self
            .activate_turn_environments(&session_configuration)
            .await;
        self.new_turn_from_configuration(sub_id, session_configuration, turn_environments, options)
            .await
    }

    pub(crate) async fn new_startup_prewarm_turn_with_sub_id(
        &self,
        sub_id: String,
    ) -> Arc<TurnContext> {
        let session_configuration = self.default_turn_configuration().await;
        self.new_startup_prewarm_turn_from_configuration(sub_id, session_configuration)
            .await
    }

    async fn default_turn_configuration(&self) -> SessionConfiguration {
        let state = self.state.lock().await;
        state.session_configuration.clone()
    }
}

#[cfg(test)]
#[path = "active_plugin_inventory_tests.rs"]
mod tests;
