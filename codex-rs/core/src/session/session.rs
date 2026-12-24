use super::environment::environment_has_full_disk_write;
use super::input_queue::InputQueue;
use super::mcp_refresh::McpRefresh;
use super::retained_context::CodeModeMessageTasks;
use super::step_context::StepContext;
use super::step_settings::ModelInfoOverrides;
use super::step_settings::StepSettings;
use super::step_settings::StepSettingsConstraints;
use super::step_settings::StepSettingsUpdate;
use super::*;
use crate::agent::api::AgentControl;
use crate::agent::host::AgentRuntimeServices;
use crate::agent::host::AgentTurnOutcomeReporter;
use crate::agent::host::InheritedSessionId;
use crate::agents_md_manager::AgentsMdManager;
use crate::agents_md_manager::SessionInstructions;
use crate::config::ConstraintError;
use crate::config::is_builtin_permission_profile_name;
use crate::environment_selection::ThreadEnvironments;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::guardian_review::PreserveReviewWrites;
use crate::hook_mcp_executor::CoreHookMcpExecutor;
use crate::mcp_tool_call::McpToolApprovalContext;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::runtime_auth::RuntimeAuthSlot;
use crate::shell_snapshot::ShellSnapshot;
use crate::shell_snapshot::SnapshotCredentialBrokerState;
use crate::state::ActiveTurn;
use crate::thread_manager::RequiredResumeSessionId;
use crate::turn_metadata::ExecutionMetadata;
use codex_analytics::ThreadProductUpdate;
use codex_attachment_store::AttachmentStore;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Cache;
use codex_extension_api::ExtensionDataInit;
use codex_http_client::ClientRouteClass;
use codex_http_client::RouteAwareClientPool;
use codex_login::auth::AgentIdentityAuthPolicy;
use codex_model_provider::SharedModelProvider;
use codex_prompts::render_model_instructions;
use codex_protocol::ContextWindowId;
use codex_protocol::SessionId;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::ProfileWorkspaceRoot;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::GuardianRetentionPolicy;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_sandboxing::SandboxType;
use codex_skills::SkillError;
use codex_thread_context_ids::ThreadContextIds;
use codex_utils_git_discovery::GitRootDiscovery;
use codex_utils_path::replace_path_and_deduplicate;
use futures::FutureExt;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

type McpToolApprovalMetadataMap =
    HashMap<(codex_mcp::McpServerKey, String), std::sync::Weak<McpToolApprovalContext>>;

/// Joins terminal publishers before their session writer closes. Native child results
/// and optional host reporters both use this barrier.
pub(crate) struct AgentOutcomeReporting {
    pub(crate) reporter: Option<Arc<dyn AgentTurnOutcomeReporter>>,
    pub(crate) handoffs: TaskTracker,
}

/// Context for an initialized model agent
///
/// A session has at most 1 running task at a time, and can be interrupted by user input.
pub(crate) struct Session {
    pub(crate) thread_id: ThreadId,
    pub(crate) is_resumed: bool,
    pub(crate) context_ids: ThreadContextIds,
    pub(crate) agent_runtime: AgentRuntimeServices,
    /// Stop admitting work before shutdown takes the last task and warmup.
    pub(super) shutting_down: CancellationToken,
    pub(crate) outcome_reporting: Option<AgentOutcomeReporting>,
    /// Drain accepted settings writes and command approval results before closing the rollout.
    pub(super) approval_publications: TaskTracker,
    /// Finish saving review evidence even if the turn that recorded it is interrupted.
    pub(super) preserve_review_writes: bool,
    pub(crate) installation_id: String,
    pub(super) tx_event: Sender<Event>,
    /// Installed by Guardian before its first review; forwards items and cancellation without
    /// transferring ownership of the private session's event receiver.
    pub(crate) parent_observer_event_tx: OnceLock<Sender<Event>>,
    pub(super) agent_status: watch::Sender<AgentStatus>,
    pub(super) state: Mutex<SessionState>,
    /// Serializes initial prefix publication until its reference context is installed.
    pub(super) initial_context_publication: Semaphore,
    /// Orders settings, retained context and realtime carryover with compaction checkpoints.
    /// Keep this separate from `state` so storage I/O does not block runtime state access.
    pub(super) thread_settings_persistence: Arc<Semaphore>,
    pub(super) code_mode_message_tasks: CodeModeMessageTasks,
    /// Serializes rebuild/apply cycles for the running proxy; each cycle
    /// rebuilds from the current SessionState while holding this lock.
    pub(super) managed_network_proxy_refresh_lock: Semaphore,
    /// The set of enabled features should be invariant for the lifetime of the
    /// session.
    pub(super) features: ManagedFeatures,
    pub(crate) isolation: codex_extension_api::SessionIsolation,
    pub(super) skip_executor_capability_discovery: bool,
    pub(crate) tool_policy: Arc<codex_extension_api::ToolPolicy>,
    pub(crate) windows_sandbox_proxy_settings_mode:
        codex_sandboxing::WindowsSandboxProxySettingsMode,
    pub(super) multi_agent_version: OnceLock<MultiAgentVersion>,
    /// Owns invalidation and serializes refreshes without blocking captured calls.
    pub(super) mcp_refresh: McpRefresh,
    /// Serializes cloud publication with capture of a step's plugin and skill snapshots.
    pub(super) cloud_catalog_preparation: super::cloud_plugins::CloudCatalogPreparation,
    /// Non-owning lookup for approval data retained by running MCP invocations.
    pub(crate) mcp_tool_approval_metadata: std::sync::Mutex<McpToolApprovalMetadataMap>,
    pub(super) mcp_elicitation_reviewer_handle: OnceLock<codex_mcp::ElicitationReviewerHandle>,
    pub(super) mcp_elicitation_lifecycle_handle: OnceLock<codex_mcp::ElicitationLifecycle>,
    pub(super) mcp_prewarm_tx: async_channel::Sender<Option<W3cTraceContext>>,
    pub(super) mcp_prewarm_shutdown: CancellationToken,
    pub(super) mcp_prewarm_task: std::sync::Mutex<Option<JoinHandle<()>>>,
    pub(crate) conversation: Arc<RealtimeConversationManager>,
    pub(crate) realtime_history: Option<Mutex<crate::realtime_history::RealtimeHistoryState>>,
    pub(crate) active_turn: Mutex<Option<ActiveTurn>>,
    pub(crate) async_hook_results: async_channel::Receiver<HookCompletedEvent>,
    pub(crate) input_queue: InputQueue,
    pub(crate) services: SessionServices,
    pub(super) git_enrichment_policy: GitEnrichmentPolicy,
    pub(super) fork_persistence: ForkPersistence,
    pub(super) history_initialization: HistoryInitialization,
    pub(super) forked_from_ordinal_exclusive: Option<u64>,
    pub(super) next_internal_sub_id: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct SessionConfiguration {
    /// Runtime provider and its provider-specific execution policy.
    pub(super) provider: SharedModelProvider,

    /// Desired configured inputs inherited by future turns.
    pub(super) step_settings: Arc<StepSettings>,
    /// Host-supplied extension data inherited by future turns.
    pub(super) turn_extension_init: ExtensionDataInit,
    /// Ordered environments inherited by future turns.
    pub(super) environments: Vec<TurnEnvironmentSelection>,
    /// Explicit startup overrides used when resolving effective model metadata.
    pub(super) model_info_overrides: ModelInfoOverrides,

    /// Developer instructions that supplement the base instructions.
    pub(super) developer_instructions: Option<String>,

    /// Base instructions for the session.
    pub(super) base_instructions: String,

    /// Permission profile state for the session. Keep the constrained profile,
    /// active profile id, and profile-defined workspace roots in sync by using
    /// the methods below instead of mutating the fields independently.
    pub(super) permission_profile_state: PermissionProfileState,
    pub(super) allow_login_shell: bool,
    pub(super) shell_environment_policy: ShellEnvironmentPolicy,
    // TODO(anp): Reconcile these legacy thread defaults with TurnEnvironment::sandbox_context;
    // internal sandbox decisions should use the selected environment's configuration.
    pub(super) windows_sandbox_level: WindowsSandboxLevel,
    pub(super) windows_sandbox_type: SandboxType,
    pub(super) use_legacy_landlock: bool,

    /// Legacy thread cwd used when a turn does not select an environment.
    pub(super) legacy_fallback_cwd: AbsolutePathBuf,
    /// Top-level runtime workspace roots, independent of explicit environment selections.
    pub(super) runtime_workspace_roots: Vec<AbsolutePathBuf>,
    /// Directory containing all Codex state for this session.
    pub(super) codex_home: AbsolutePathBuf,
    /// Optional user-facing name for the thread, updated during the session.
    pub(super) thread_name: Option<String>,
    /// Thread-owned plugin selection inherited by future turns.
    pub(super) disabled_plugin_ids: Vec<String>,
    /// Recorder policy resolved at startup and shared with persisted settings.
    pub(super) guardian_retention: Option<GuardianRetentionPolicy>,

    // TODO(pakrym): Remove config from here
    pub(super) original_config_do_not_use: Arc<Config>,
    /// Optional service name tag for session metrics.
    pub(super) metrics_service_name: Option<String>,
    pub(super) app_server_client_name: Option<String>,
    pub(super) app_server_client_version: Option<String>,
    /// Guardian reviewer identity is trusted only when established during an in-memory spawn.
    pub(super) trusted_guardian_reviewer: bool,
    /// Source of the session (cli, vscode, exec, mcp, ...)
    pub(super) session_source: SessionSource,
    /// Whether native lineage or the trusted host restricts this session's root-only capabilities.
    pub(super) root_capabilities_restricted: bool,
    /// Persisted thread history contract selected when this thread was created.
    pub(super) history_mode: ThreadHistoryMode,
    /// Immediate history source copied into this thread, when this thread was forked.
    pub(super) forked_from_thread_id: Option<ThreadId>,
    /// Immediate control/spawn parent for this thread, when it has one.
    pub(super) parent_thread_id: Option<ThreadId>,
    /// Optional analytics source classification for this thread.
    pub(super) thread_source: Option<ThreadSource>,
    /// Effective originator used for this thread's Responses requests and analytics events.
    pub(super) originator: String,
    /// Active tools used to build the next model request.
    pub(crate) dynamic_tools: Arc<[DynamicToolSpec]>,
    pub(super) user_shell_override: Option<shell::Shell>,
}

impl SessionConfiguration {
    pub(super) fn environment_defaults(&self) -> ThreadEnvironmentDefaults {
        ThreadEnvironmentDefaults::new(
            self.inferred_environment_config(),
            self.windows_sandbox_type,
        )
    }

    pub(super) fn cwd(&self) -> &AbsolutePathBuf {
        &self.legacy_fallback_cwd
    }

    pub(crate) fn codex_home(&self) -> &AbsolutePathBuf {
        &self.codex_home
    }

    pub(super) fn inferred_environment_config(&self) -> EnvironmentConfig {
        EnvironmentConfig {
            environment_hooks: Default::default(),
            allow_login_shell: self.allow_login_shell,
            workspace_roots: Vec::new(),
            permission_profile: self.permission_profile_state.snapshot(),
            shell_environment_policy: self.shell_environment_policy.clone(),
            windows_sandbox_level: self.windows_sandbox_level,
            windows_sandbox_type: self
                .original_config_do_not_use
                .windows_sandbox_type_from_config(),
            use_legacy_landlock: self.use_legacy_landlock,
            exec_policy: None,
            plugins: Default::default(),
            mcp_policy: None,
            network_policy: None,
            selected_capability_roots: Vec::new(),
        }
    }

    pub(super) fn permission_profile(&self) -> PermissionProfile {
        self.permission_profile_state.permission_profile().clone()
    }

    fn materialized_permission_profile(
        &self,
        environments: &[TurnEnvironmentSelection],
    ) -> PermissionProfile {
        let workspace_roots = ThreadEnvironments::default_workspace_roots_for(environments);
        self.permission_profile()
            .materialize_project_roots_with_workspace_roots(&workspace_roots)
    }

    fn effective_permission_profile(
        &self,
        environments: &[TurnEnvironmentSelection],
    ) -> PermissionProfile {
        ThreadEnvironments::default_config_for(environments)
            .map(|config| {
                config
                    .permission_profile
                    .permission_profile()
                    .clone()
                    .materialize_project_roots_with_path_uris(&config.workspace_roots)
            })
            .unwrap_or_else(|| self.materialized_permission_profile(environments))
    }

    pub(super) fn active_permission_profile(&self) -> Option<ActivePermissionProfile> {
        self.permission_profile_state.active_permission_profile()
    }

    pub(super) fn apply_permission_profile_to_permissions(
        &self,
        permissions: &mut crate::config::Permissions,
    ) {
        permissions.set_permission_profile_state(self.permission_profile_state.clone());
    }

    #[cfg(test)]
    pub(super) fn set_permission_profile_for_tests(
        &mut self,
        permission_profile: PermissionProfile,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .set_legacy_permission_profile(permission_profile)
    }

    pub(super) fn file_system_sandbox_policy(
        &self,
        environments: &[TurnEnvironmentSelection],
    ) -> FileSystemSandboxPolicy {
        self.materialized_permission_profile(environments)
            .file_system_sandbox_policy()
    }

    pub(super) fn thread_config_snapshot(
        &self,
        environment_selections: Vec<TurnEnvironmentSelection>,
    ) -> ThreadConfigSnapshot {
        let workspace_roots =
            ThreadEnvironments::default_workspace_roots_for(&environment_selections);
        // TODO(anp): Render each selected environment's effective permissions in the thread summary.
        let permission_profile = ThreadEnvironments::default_config_for(&environment_selections)
            .map(|config| config.permission_profile.clone())
            .unwrap_or_else(|| self.permission_profile_state.snapshot());
        ThreadConfigSnapshot {
            request_country: self.step_settings.request_country.clone(),
            model: self.step_settings.collaboration_mode.model().to_string(),
            model_provider_id: self.original_config_do_not_use.model_provider_id.clone(),
            service_tier: self.step_settings.service_tier.clone(),
            approval_policy: self.step_settings.approval_policy.value(),
            approvals_reviewer: self.step_settings.approvals_reviewer,
            permission_profile: self.effective_permission_profile(&environment_selections),
            full_access: codex_protocol::protocol::has_full_access(
                self.step_settings.approval_policy.value(),
                &self.permission_profile(),
                environment_selections
                    .iter()
                    .map(|environment| &environment.config),
            ),
            active_permission_profile: permission_profile.active_permission_profile(),
            environments: TurnEnvironmentSelections::new(
                self.legacy_fallback_cwd.clone(),
                environment_selections,
            ),
            workspace_roots,
            profile_workspace_roots: permission_profile.profile_workspace_roots().to_vec(),
            ephemeral: self.original_config_do_not_use.ephemeral,
            reasoning_effort: self.step_settings.collaboration_mode.reasoning_effort(),
            reasoning_summary: self.step_settings.reasoning_summary,
            personality: self.step_settings.personality,
            collaboration_mode: self.step_settings.collaboration_mode.clone(),
            session_source: self.session_source.clone(),
            history_mode: self.history_mode,
            forked_from_thread_id: self.forked_from_thread_id,
            parent_thread_id: self.parent_thread_id,
            thread_source: self.thread_source.clone(),
            originator: self.originator.clone(),
            disabled_plugin_ids: self.disabled_plugin_ids.clone(),
            turn_extension_init: self.turn_extension_init.clone(),
        }
    }

    /// Captures thread-owned settings for persistence and resume.
    pub(super) fn thread_settings_snapshot(
        &self,
        environment_selections: &[TurnEnvironmentSelection],
    ) -> ThreadSettingsSnapshot {
        let collaboration_mode = self.step_settings.mode_on_resume();
        ThreadSettingsSnapshot {
            spawn_environment_ids: self
                .original_config_do_not_use
                .spawn_environment_ids
                .clone(),
            spawn_service_tier_override: self.step_settings.spawn_service_tier_override.clone(),
            model: self.step_settings.collaboration_mode.model().to_string(),
            model_provider_id: self.original_config_do_not_use.model_provider_id.clone(),
            service_tier: self.step_settings.service_tier.clone(),
            approval_policy: self.step_settings.approval_policy.value(),
            approvals_reviewer: self.step_settings.approvals_reviewer,
            requested_approvals_reviewer: self
                .original_config_do_not_use
                .requested_approvals_reviewer,
            permission_profile: self.materialized_permission_profile(environment_selections),
            // Resume must re-resolve a named fallback's read restrictions. Built-in
            // fallbacks have no custom rules and can retain their saved policy.
            active_permission_profile: self.active_permission_profile().or_else(|| {
                self.permission_profile_state
                    .constrained_profile()
                    .filter(|profile| !is_builtin_permission_profile_name(&profile.id))
                    .cloned()
            }),
            cwd: self.legacy_fallback_cwd.clone(),
            runtime_workspace_roots: Some(self.runtime_workspace_roots.clone()),
            reasoning_effort: collaboration_mode.reasoning_effort(),
            reasoning_summary: self.step_settings.reasoning_summary,
            personality: self.step_settings.personality,
            collaboration_mode,
            disabled_plugin_ids: self.disabled_plugin_ids.clone(),
            guardian_retention: self.guardian_retention,
        }
    }

    /// Captures thread-owned settings and their separately owned environments.
    pub(super) fn restorable_thread_settings(
        &self,
        environment_selections: Vec<TurnEnvironmentSelection>,
    ) -> CodexThreadSettingsOverrides {
        CodexThreadSettingsOverrides {
            environments: Some(TurnEnvironmentRequests::new(
                self.legacy_fallback_cwd.clone(),
                environment_selections
                    .into_iter()
                    .map(TurnEnvironmentSelection::into_request)
                    .collect(),
            )),
            runtime_workspace_roots: Some(self.runtime_workspace_roots.clone()),
            profile_workspace_roots: Some(
                self.permission_profile_state
                    .profile_workspace_roots()
                    .to_vec(),
            ),
            approval_policy: Some(self.step_settings.approval_policy.value()),
            approvals_reviewer: Some(self.step_settings.approvals_reviewer),
            requested_approvals_reviewer: self
                .original_config_do_not_use
                .requested_approvals_reviewer,
            permission_profile: Some(self.permission_profile()),
            active_permission_profile: self.active_permission_profile(),
            windows_sandbox_level: Some(self.windows_sandbox_level),
            summary: self.step_settings.reasoning_summary,
            service_tier: Some(self.step_settings.service_tier.clone()),
            collaboration_mode: Some(self.step_settings.mode_on_resume()),
            personality: self.step_settings.personality,
            disabled_plugin_ids: Some(self.disabled_plugin_ids.clone()),
            turn_extension_init: Some(self.turn_extension_init.clone()),
            ..Default::default()
        }
    }

    pub(super) fn validate(
        &self,
        environments: &[TurnEnvironmentSelection],
    ) -> ConstraintResult<()> {
        self.step_settings
            .validate(&self.step_settings_constraints(environments))?;
        super::environment::validate_environment_configs(
            environments,
            &self.original_config_do_not_use.features,
            self.original_config_do_not_use
                .spawn_environment_ids
                .as_deref(),
        )
    }

    pub(super) fn step_settings_constraints(
        &self,
        environments: &[TurnEnvironmentSelection],
    ) -> StepSettingsConstraints<'_> {
        let thread_full_write = |selection: &[TurnEnvironmentSelection]| {
            self.file_system_sandbox_policy(selection)
                .has_full_disk_write_access()
        };
        StepSettingsConstraints {
            requirements: self
                .original_config_do_not_use
                .config_layer_stack
                .requirements(),
            guardian_approval_enabled: self
                .original_config_do_not_use
                .features
                .enabled(Feature::GuardianApproval),
            trusted_guardian_reviewer: self.trusted_guardian_reviewer,
            has_full_disk_write_access: if environments.is_empty() {
                thread_full_write(environments)
            } else {
                let profile = self.permission_profile_state.permission_profile();
                environments.iter().any(|env| {
                    environment_has_full_disk_write(env, profile)
                        .unwrap_or_else(|| thread_full_write(std::slice::from_ref(env)))
                })
            },
        }
    }

    /// Applies fields normalized against this configuration at admission.
    pub(super) fn apply(
        &self,
        updates: &SessionSettingsUpdate,
        current_environments: &[TurnEnvironmentSelection],
    ) -> ConstraintResult<Self> {
        let mut next_configuration = self.clone();
        if let Some(turn_extension_init) = &updates.turn_extension_init {
            next_configuration.turn_extension_init = turn_extension_init.clone();
        }
        if let Some(disabled_plugin_ids) = &updates.disabled_plugin_ids {
            next_configuration.disabled_plugin_ids = disabled_plugin_ids.clone();
        }
        if let Some(windows_sandbox_level) = updates.windows_sandbox_level {
            next_configuration.windows_sandbox_level = windows_sandbox_level;
        }

        let current_cwd = self.cwd().clone();
        if let Some(environments) = &updates.environments {
            next_configuration.legacy_fallback_cwd = environments.legacy_fallback_cwd.clone();
            next_configuration.environments = environments.environments.clone();
        }
        let cwd_changed = next_configuration.legacy_fallback_cwd != current_cwd;
        if let Some(runtime_workspace_roots) = &updates.runtime_workspace_roots {
            next_configuration.runtime_workspace_roots = runtime_workspace_roots.clone();
        } else if cwd_changed {
            next_configuration.runtime_workspace_roots = replace_path_and_deduplicate(
                next_configuration.runtime_workspace_roots,
                current_cwd.as_path(),
                next_configuration.legacy_fallback_cwd.clone(),
            );
        }

        if let Some(permission_profile) = updates.permission_profile.clone() {
            let snapshot = match updates.active_permission_profile.clone() {
                Some(active) => PermissionProfileSnapshot::active_with_profile_workspace_roots(
                    permission_profile,
                    active,
                    updates.profile_workspace_roots.clone().unwrap_or_default(),
                ),
                None => PermissionProfileSnapshot::legacy(permission_profile),
            };
            next_configuration
                .permission_profile_state
                .set_permission_profile_snapshot(snapshot)?;
            if let Some(active_permission_profile) = next_configuration.active_permission_profile()
            {
                let mut config = (*next_configuration.original_config_do_not_use).clone();
                let permission_profile = next_configuration.permission_profile();
                config.permissions.network = config
                    .network_proxy_spec_for_active_permission_profile(
                        &active_permission_profile,
                        &permission_profile,
                    )
                    .map_err(|err| ConstraintError::InvalidValue {
                        field_name: "default_permissions",
                        candidate: active_permission_profile.id.clone(),
                        allowed: format!(
                            "configured permission profile with valid network policy ({err})"
                        ),
                        requirement_source: codex_config::RequirementSource::Unknown,
                    })?;
                config
                    .permissions
                    .set_permission_profile_from_session_snapshot(
                        PermissionProfileSnapshot::active(
                            permission_profile,
                            active_permission_profile,
                        ),
                    )?;
                next_configuration.original_config_do_not_use = Arc::new(config);
            }
        }
        if let Some(app_server_client_name) = updates.app_server_client_name.clone() {
            next_configuration.app_server_client_name = Some(app_server_client_name);
        }
        if let Some(app_server_client_version) = updates.app_server_client_version.clone() {
            next_configuration.app_server_client_version = Some(app_server_client_version);
        }
        let next_environments = updates
            .environments
            .as_ref()
            .map_or(current_environments, |environments| {
                environments.environments.as_slice()
            });
        super::environment::validate_environment_configs(
            next_environments,
            &next_configuration.original_config_do_not_use.features,
            self.original_config_do_not_use
                .spawn_environment_ids
                .as_deref(),
        )?;
        // Apply step settings last: the proposed permissions and environment
        // selections must be complete before deriving their validation constraints.
        let mut next = self.step_settings.apply(
            &updates.step_settings,
            &next_configuration.step_settings_constraints(next_environments),
        )?;
        // Ordinary turns can echo the current effort. Only a thread edit or a
        // different selection should replace the preference used on resume.
        if let Some(previous) = &next.effort_before_override {
            let current = &self.step_settings.collaboration_mode;
            let mode = &mut next.collaboration_mode;
            let model_changed = mode.model() != current.model();
            if model_changed
                && updates.step_settings.effort.is_none()
                && updates.step_settings.collaboration_mode.is_none()
            {
                mode.settings.reasoning_effort.clone_from(previous);
            }
            if updates.persist_effort
                || model_changed
                || mode.settings.reasoning_effort != current.settings.reasoning_effort
            {
                next.effort_before_override = None;
            }
        }
        next_configuration.step_settings = Arc::new(next);
        if let Some(reviewer) = updates
            .requested_approvals_reviewer
            .or(updates.step_settings.approvals_reviewer)
            && next_configuration
                .original_config_do_not_use
                .requested_approvals_reviewer
                != Some(reviewer)
        {
            Arc::make_mut(&mut next_configuration.original_config_do_not_use)
                .requested_approvals_reviewer = Some(reviewer);
        }
        if !next_configuration.trusted_guardian_reviewer
            && updates.step_settings.approvals_reviewer.is_none()
            && self.step_settings.collaboration_mode.model()
                != next_configuration.step_settings.collaboration_mode.model()
        {
            let reviewer = crate::config::resolve_guardian_reviewer(
                next_configuration
                    .original_config_do_not_use
                    .requested_approvals_reviewer
                    .unwrap_or(self.step_settings.approvals_reviewer),
                Some(next_configuration.step_settings.collaboration_mode.model()),
                next_configuration
                    .original_config_do_not_use
                    .config_layer_stack
                    .requirements(),
            )?;
            Arc::make_mut(&mut next_configuration.step_settings).approvals_reviewer = reviewer;
        }
        Ok(next_configuration)
    }
}

/// The configuration and public snapshot published by one settings commit.
pub(crate) struct SessionSettingsCommit {
    pub(crate) configuration: SessionConfiguration,
    pub(crate) snapshot: ThreadSettingsSnapshot,
    /// Receipt for the host's local acceptance of this commit, when applicable.
    pub(crate) host_acceptance: Option<Shared<BoxFuture<'static, Result<(), String>>>>,
}

#[derive(Default, Clone)]
pub(crate) struct SessionSettingsUpdate {
    pub(crate) step_settings: StepSettingsUpdate,
    pub(crate) requested_approvals_reviewer: Option<ApprovalsReviewer>,
    /// Omission preserves the current data; an empty initializer clears it.
    pub(crate) turn_extension_init: Option<ExtensionDataInit>,
    pub(crate) environments: Option<TurnEnvironmentSelections>,
    pub(crate) runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub(crate) profile_workspace_roots: Option<Vec<ProfileWorkspaceRoot>>,
    /// Compatibility input consumed when normalizing settings at admission.
    pub(crate) sandbox_policy: Option<SandboxPolicy>,
    pub(crate) permission_profile: Option<PermissionProfile>,
    pub(crate) active_permission_profile: Option<ActivePermissionProfile>,
    pub(crate) windows_sandbox_level: Option<WindowsSandboxLevel>,
    pub(crate) service_tier_for_turn: Option<String>,
    /// An explicit thread edit can make even the current temporary effort durable.
    pub(crate) persist_effort: bool,
    /// An explicit settings reply waits for host acceptance and can retry an observed failure.
    pub(crate) host_acceptance_in_reply: bool,
    pub(crate) app_server_client_name: Option<String>,
    pub(crate) app_server_client_version: Option<String>,
    pub(crate) disabled_plugin_ids: Option<Vec<String>>,
}

pub(crate) struct AppServerClientMetadata {
    pub(crate) client_name: Option<String>,
    pub(crate) client_version: Option<String>,
}

async fn warm_plugins_and_skills_for_session_init(
    config: Arc<Config>,
    plugins_manager: Arc<PluginsManager>,
    skills_service: Arc<HostSkillsService>,
    turn_environments: &TurnEnvironmentSnapshot,
    extensions: &codex_extension_api::ExtensionRegistry<Config>,
    session_source: &SessionSource,
    isolation: codex_extension_api::SessionIsolation,
) -> Vec<SkillError> {
    if isolation == codex_extension_api::SessionIsolation::Explicit
        || crate::guardian::is_basic_session_source(session_source)
    {
        return Vec::new();
    }
    let plugins_input = config.plugins_config_input();
    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
    if config.features.enabled(Feature::SkipHostSkillDiscovery)
        && !extensions.requires_host_skill_discovery()
    {
        return Vec::new();
    }

    let effective_skill_roots = plugin_outcome.effective_plugin_skill_roots();
    let (skills_input, fs) = crate::skills::skills_load_input_for_environments(
        &config,
        &plugins_manager,
        effective_skill_roots,
        turn_environments,
    );
    let access =
        fs.map(|environment| environment.fs_accessor(/*additional_permissions*/ None));
    skills_service
        .snapshot_for_config_on_executor(
            &skills_input,
            fs.zip(access.as_ref()).map(|(environment, access)| {
                (
                    environment.environment().filesystem_ref(),
                    access as &dyn codex_file_system::EnvironmentAccess,
                )
            }),
        )
        .await
        .outcome()
        .errors
        .clone()
}

impl Session {
    pub(crate) fn turn_starts_closed(&self) -> bool {
        self.shutting_down.is_cancelled()
            || self.conversation.history_recovery_required()
            || self
                .services
                .local_agent_runtime
                .suspension_root()
                .is_some()
    }

    pub(super) async fn effective_thread_config_snapshot(
        &self,
        configuration: &SessionConfiguration,
        environments: Vec<TurnEnvironmentSelection>,
    ) -> ThreadConfigSnapshot {
        let mut snapshot = configuration.thread_config_snapshot(environments);
        let model_info = Box::pin(configuration.step_settings.resolve_model_info(
            self.services.models_manager.as_ref(),
            &configuration.model_info_overrides,
        ))
        .await;
        snapshot.service_tier = get_service_tier(
            snapshot.service_tier.take(),
            &configuration.original_config_do_not_use.features,
            &model_info,
        );
        snapshot
    }

    /// Returns the concrete identity for this thread.
    pub(crate) fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    /// Returns the identity shared by the root thread and all descendant threads.
    pub(crate) fn session_id(&self) -> SessionId {
        self.services.agent_control.identity()
    }

    pub(crate) async fn originator(&self) -> String {
        let state = self.state.lock().await;
        state.session_configuration.originator.clone()
    }

    pub(crate) async fn dynamic_tools(&self) -> Arc<[DynamicToolSpec]> {
        let state = self.state.lock().await;
        Arc::clone(&state.session_configuration.dynamic_tools)
    }

    pub(crate) async fn responses_metadata(
        &self,
        step_context: &StepContext,
        request_kind: CodexResponsesRequestKind,
    ) -> CodexResponsesMetadata {
        let state = self.state.lock().await;
        let (window_id, window_number, context_window_id) = self.current_window_from_state(&state);
        drop(state);
        let mut responses_metadata = step_context.turn.turn_metadata_state.to_responses_metadata(
            self.installation_id.clone(),
            window_id,
            request_kind,
        );
        ExecutionMetadata::from_settings(&step_context.settings).apply_to(&mut responses_metadata);
        responses_metadata.request_country = step_context.settings.request_country().clone();
        responses_metadata.guardian_recorded_items = self.parent_observer_event_tx.get().is_some();
        if responses_metadata.subagent_header.as_deref()
            == Some(crate::guardian::GUARDIAN_REVIEWER_NAME)
            && let Some(pending) = self
                .services
                .thread_extension_data
                .get::<crate::guardian::PendingReviewRouting>()
            && let Some(parent) = &pending.0
            && responses_metadata.parent_response_id.as_deref() == Some(parent.id.as_str())
        {
            responses_metadata.parent_routing_affinity = parent.routing_affinity.clone();
        }
        responses_metadata.tool_namespaces_info = if step_context
            .turn
            .config
            .tool_registry
            .turn_metadata_includes_tool_info
            && step_context.settings.model_info.use_responses_lite
        {
            step_context.tool_router.tool_namespaces_info().cloned()
        } else {
            None
        };
        self.with_window_and_fork_metadata(
            &step_context.turn,
            responses_metadata,
            window_number,
            context_window_id,
        )
    }

    // TODO(CDXENT-454): Build the compaction request and metadata from the captured execution.
    // Remote compaction currently attaches only finalized tool inventory because the rest of the
    // request remains turn-backed; local compaction does not have a finalized request inventory.
    pub(crate) async fn compaction_responses_metadata(
        &self,
        step_context: &StepContext,
        compaction_metadata: CompactionTurnMetadata,
    ) -> CodexResponsesMetadata {
        self.compaction_responses_metadata_for_window(
            step_context,
            compaction_metadata,
            self.current_window().await,
        )
    }

    pub(crate) fn compaction_responses_metadata_for_window(
        &self,
        step_context: &StepContext,
        compaction_metadata: CompactionTurnMetadata,
        (window_id, window_number, context_window_id): (String, u64, ContextWindowId),
    ) -> CodexResponsesMetadata {
        let turn_context = &step_context.turn;
        let mut responses_metadata = turn_context.turn_metadata_state.to_responses_metadata(
            self.installation_id.clone(),
            window_id,
            CodexResponsesRequestKind::Compaction(compaction_metadata),
        );
        responses_metadata.request_country = step_context.settings.request_country().clone();
        self.with_window_and_fork_metadata(
            turn_context,
            responses_metadata,
            window_number,
            context_window_id,
        )
    }

    pub(crate) fn with_window_and_fork_metadata(
        &self,
        turn_context: &TurnContext,
        mut responses_metadata: CodexResponsesMetadata,
        window_number: u64,
        context_window_id: ContextWindowId,
    ) -> CodexResponsesMetadata {
        if matches!(
            responses_metadata.request_kind,
            Some(CodexResponsesRequestKind::Turn | CodexResponsesRequestKind::Compaction(_))
        ) && crate::guardian::is_basic_session_source(&turn_context.session_source)
        {
            responses_metadata.guardian_replay_tool = self
                .services
                .thread_extension_data
                .get::<codex_tools::ResponsesApiNamespace>();
        }
        CodexResponsesMetadata {
            history_initialization: Some(self.history_initialization),
            window_number: Some(window_number),
            context_window_id: Some(context_window_id),
            analytics_enabled: Some(self.services.analytics_events_client.is_enabled()),
            history_ingest_requested: turn_context.config.history_notes().history.then_some(true),
            forked_from_ordinal_exclusive: self
                .forked_from_ordinal_exclusive
                .filter(|_| responses_metadata.forked_from_thread_id.is_some()),
            ..responses_metadata
        }
    }

    #[instrument(name = "session_init", level = "info", skip_all)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        startup: Option<Arc<super::startup::SessionStartup>>,
        mut session_configuration: SessionConfiguration,
        attached_thread: bool,
        prompt_cache_key: PromptCacheKey,
        environment_selections: &[TurnEnvironmentSelection],
        config: Arc<Config>,
        mut instructions: SessionInstructions,
        installation_id: String,
        auth_manager: Arc<AuthManager>,
        runtime_auth: RuntimeAuthSlot,
        models_manager: SharedModelsManager,
        git_root_discovery: Arc<GitRootDiscovery>,
        model_info: CatalogModel,
        exec_policy: Arc<ExecPolicyManager>,
        tx_event: Sender<Event>,
        agent_status: watch::Sender<AgentStatus>,
        mut initial_history: InitialHistory,
        history_initialization: HistoryInitialization,
        fork_persistence: ForkPersistence,
        session_source: SessionSource,
        skills_service: Arc<HostSkillsService>,
        plugins_manager: Arc<PluginsManager>,
        mcp_manager: Arc<McpManager>,
        network_proxy_hosting: crate::NetworkProxyHosting,
        code_mode_session_provider: Arc<dyn codex_code_mode::CodeModeSessionProvider>,
        extensions: Arc<codex_extension_api::ExtensionRegistry<crate::config::Config>>,
        mut thread_extension_init: ExtensionDataInit,
        client_mcp_extensions: ClientMcpExtensions,
        agent_control: AgentControlInit,
        reserved_thread_id: Option<ThreadId>,
        environment_manager: Arc<EnvironmentManager>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        inherited_model_id_mapping: Option<Arc<SessionModelIdMapping>>,
        analytics_events_client: Option<AnalyticsEventsClient>,
        image_store: Arc<dyn AttachmentStore>,
        thread_store: Arc<dyn ThreadStore>,
        create_preparation: Option<ThreadStoreCreatePreparation>,
        resume_preparation: Option<ThreadStoreResumePreparation>,
        parent_rollout_thread_trace: ThreadTraceContext,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
        external_time_provider: Option<Arc<dyn TimeProvider>>,
        multi_agent_version: Option<MultiAgentVersion>,
        git_enrichment_policy: GitEnrichmentPolicy,
        windows_sandbox_proxy_settings_mode: codex_sandboxing::WindowsSandboxProxySettingsMode,
    ) -> anyhow::Result<Arc<Self>> {
        debug!(
            "Configuring session: model={}; provider={:?}",
            session_configuration
                .step_settings
                .collaboration_mode
                .model(),
            session_configuration.provider
        );
        let base_instructions_provenance = if config.base_instructions.is_some() {
            Some(
                config
                    .base_instructions_provenance
                    .clone()
                    .unwrap_or(BaseInstructionsProvenance::Custom),
            )
        } else if let Some(inherited_base_instructions) = initial_history.get_base_instructions() {
            let BaseInstructions { text, provenance } = inherited_base_instructions;
            provenance.or_else(|| {
                (text == render_model_instructions(&model_info)).then(|| {
                    BaseInstructionsProvenance::Model {
                        model: model_info.slug.clone(),
                    }
                })
            })
        } else {
            Some(BaseInstructionsProvenance::Model {
                model: model_info.slug.clone(),
            })
        };
        let forked_from_id = session_configuration
            .forked_from_thread_id
            .or_else(|| initial_history.forked_from_id());
        session_configuration.forked_from_thread_id = forked_from_id;
        let forked_from_ordinal_exclusive = match &fork_persistence {
            ForkPersistence::Referenced { history_base, .. } => {
                history_base.map(|position| position.end_ordinal_exclusive)
            }
            ForkPersistence::Copied | ForkPersistence::CopiedDeferred => match &initial_history {
                InitialHistory::Resumed(resumed) => {
                    // Both local and CCA thread stores place the resumed thread's
                    // canonical SessionMeta first. Never inspect inherited metadata:
                    // an ancestor's history_base describes a different fork boundary.
                    resumed.history.first().and_then(|item| match item {
                        RolloutItem::SessionMeta(meta)
                            if meta.meta.id == resumed.conversation_id =>
                        {
                            codex_rollout::forked_from_ordinal_exclusive(
                                &meta.meta,
                                resumed.rollout_path.as_deref(),
                            )
                        }
                        _ => None,
                    })
                }
                InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
            },
        }
        .filter(|_| forked_from_id.is_some());
        let parent_thread_id = session_configuration
            .parent_thread_id
            .or_else(|| initial_history.get_resumed_parent_thread_id());
        session_configuration.parent_thread_id = parent_thread_id;
        let is_paginated_subagent = matches!(
            session_configuration.history_mode,
            ThreadHistoryMode::Paginated
        ) && matches!(
            session_configuration.thread_source.as_ref(),
            Some(ThreadSource::Subagent | ThreadSource::GuardianReview)
        );
        let prepare_ids = InitialHistory::initialize_context_ids;
        // New threads need their window ID to create the rollout. Resumes initialize once the
        // writer has validated or refreshed the history snapshot.
        let new_thread_ids = (!matches!(initial_history, InitialHistory::Resumed(_)))
            .then(|| prepare_ids(&initial_history));
        let reset_fork_window = config.features.enabled(Feature::TokenBudget);
        let subagent = session_configuration.session_source.is_non_root_agent();
        let restore_fork_window = matches!(&initial_history, InitialHistory::Forked(_))
            && (config.history_notes().enabled() || (subagent && reset_fork_window));
        if let (InitialHistory::Forked(records), Some(ids)) =
            (&mut initial_history, &new_thread_ids)
        {
            let prepare_item = |item: &mut ResponseItemEnvelope| {
                if restore_fork_window && !subagent {
                    TokenBudgetContext::refresh_root_hint(&mut item.item, &ids.initial_window_id);
                }
                assign_missing_item_id(&mut item.item, &ids.context_ids);
            };
            // Copied events are written again. Their write-time policy is absent on disk
            // and may belong to the parent when the history came from memory.
            let copies_paginated_history = session_configuration.history_mode
                == ThreadHistoryMode::Paginated
                && matches!(
                    fork_persistence,
                    ForkPersistence::Copied | ForkPersistence::CopiedDeferred
                );
            for record in records {
                match record {
                    RolloutItem::EventMsg { event, metadata } if copies_paginated_history => {
                        apply_mcp_argument_policy(&config.features, event, metadata);
                    }
                    RolloutItem::ResponseItem(item) => prepare_item(item),
                    RolloutItem::Compacted(checkpoint) if restore_fork_window => {
                        if !subagent && let Some(items) = &mut checkpoint.replacement_history {
                            items.iter_mut().for_each(prepare_item);
                        }
                        checkpoint.window_number = Some(0);
                        checkpoint.first_window_id = Some(ids.initial_window_id.clone());
                        checkpoint.previous_window_id = None;
                        checkpoint.window_id = Some(ids.initial_window_id.clone());
                    }
                    _ => {}
                }
            }
        }
        let multi_agent_version = multi_agent_version.map(OnceLock::from).unwrap_or_default();
        let initial_multi_agent_version = multi_agent_version.get().copied();

        let thread_id = match (&initial_history, reserved_thread_id) {
            (
                InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_),
                Some(thread_id),
            ) => thread_id,
            (InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_), None) => {
                agent_control.runtime().generate_thread_id()
            }
            (InitialHistory::Resumed(resumed_history), None) => resumed_history.conversation_id,
            (InitialHistory::Resumed(_), Some(_)) => {
                return Err(anyhow::anyhow!(
                    "reserved thread ID cannot be used when resuming a thread"
                ));
            }
        };
        let required_cyber_access_programs =
            thread_extension_init.get::<crate::cyber_access_program::RequiredCyberAccessPrograms>();
        let inherited_session_id = thread_extension_init
            .remove::<InheritedSessionId>()
            .map(|inherited| inherited.0);
        if inherited_session_id == Some(SessionId::from(thread_id)) {
            return Err(CodexErr::InvalidRequest(
                "an inherited agent session ID must differ from the child thread ID".to_string(),
            )
            .into());
        }
        let skip_executor_capability_discovery = thread_extension_init
            .remove::<super::SkipExecutorCapabilityDiscovery>()
            .is_some();
        let isolation = thread_extension_init
            .get::<codex_extension_api::SessionIsolation>()
            .map(|policy| *policy)
            .unwrap_or_default();
        if !session_configuration.session_source.is_non_root_agent()
            && isolation == codex_extension_api::SessionIsolation::Inherit
        {
            instructions.thread_provider = agent_control
                .runtime()
                .root_thread_instructions_provider(thread_id, instructions.thread_provider);
        }
        let source_meta = initial_history
            .get_rollout_items()
            .iter()
            .find_map(|item| match item {
                RolloutItem::SessionMeta(meta) => Some(&meta.meta),
                _ => None,
            });
        let fork_source = source_meta
            .filter(|_| {
                matches!(initial_history, InitialHistory::Forked(_))
                    && !session_configuration.session_source.is_non_root_agent()
            })
            .map(|meta| meta.session_id);
        let ephemeral_fork_source = fork_source.filter(|_| config.ephemeral);
        let resumed_meta =
            source_meta.filter(|_| matches!(initial_history, InitialHistory::Resumed(_)));
        let required_resume_session_id = thread_extension_init
            .remove::<RequiredResumeSessionId>()
            .map(|required| required.0);
        // Recover a legacy V1 child's owner even if the current config disables agents.
        let resumed_session_id = if required_resume_session_id.is_none()
            && let Some(meta) = resumed_meta
            && meta.session_id == SessionId::from(thread_id)
            && matches!(
                session_configuration.session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
            )
            && let AgentControlInit::Local(control) = &agent_control
        {
            control
                .resolve_agent_session_id(thread_id, Some(meta))
                .await
                .unwrap_or_default()
        } else {
            resumed_meta.map(|meta| meta.session_id)
        };
        // Legacy subagent rollouts synthesized session_id from their own thread ID.
        let resumed_session_id = resumed_session_id.filter(|session_id| {
            !session_configuration.session_source.is_non_root_agent()
                || *session_id != SessionId::from(thread_id)
        });
        // session_id is equal to the root thread's ID.
        let session_id = required_resume_session_id
            .or(resumed_session_id)
            .or(inherited_session_id)
            .unwrap_or_else(|| {
                if session_configuration.session_source.is_non_root_agent() {
                    agent_control.control().identity()
                } else {
                    SessionId::from(thread_id)
                }
            });
        let owns_session = session_id == SessionId::from(thread_id);
        // Hold the session (or independent fork source) across startup awaits.
        let model_id_mapping = match inherited_model_id_mapping {
            Some(mapping) if owns_session || mapping.session_id() == session_id => mapping,
            None | Some(_) => {
                let mapping_session_id = fork_source.filter(|_| owns_session).unwrap_or(session_id);
                // A worker's rollout lifetime never selects the session's backing store.
                let ephemeral =
                    config.ephemeral && mapping_session_id == SessionId::from(thread_id);
                super::model_id_mapping::for_session(
                    mapping_session_id,
                    source_meta,
                    agent_control.runtime(),
                    thread_store.as_ref(),
                    ephemeral,
                )
                .await?
            }
        };
        let inherited_items = agent_control
            .runtime()
            .retained_items_for_fresh_child(&initial_history, &session_source)
            .await;
        let has_provided_agent_control =
            matches!(&agent_control, AgentControlInit::Provided { .. });
        let (agent_control, local_agent_runtime): (Arc<dyn AgentControl>, _) = match agent_control {
            AgentControlInit::Local(control) => {
                let control = control.with_session_id(
                    session_id,
                    config
                        .effective_agent_max_threads(MultiAgentVersion::V2)
                        .unwrap_or(usize::MAX),
                );
                if parent_thread_id.is_none() {
                    control.propagate_config_update(AgentConfigUpdate::ServiceTier(
                        session_configuration
                            .step_settings
                            .service_tier
                            .clone()
                            .or_else(|| config.service_tier.clone()),
                    ));
                }
                let runtime = control.runtime.clone();
                (Arc::new(control), runtime)
            }
            AgentControlInit::Provided { control, runtime } => {
                let controller_id = control.identity();
                if controller_id != session_id {
                    return Err(CodexErr::InvalidRequest(format!(
                        "agent controller identity {controller_id} does not match session identity {session_id}"
                    ))
                    .into());
                }
                (control, runtime)
            }
        };
        let time_provider = crate::current_time::resolve_time_provider(
            config.current_time_reminder.as_ref(),
            external_time_provider,
        )?;
        let selected_capability_roots = thread_extension_init
            .get::<Vec<SelectedCapabilityRoot>>()
            .map(|roots| roots.as_ref().clone())
            .unwrap_or_default();
        thread_extension_init.insert(codex_extension_api::ThreadOriginator(
            session_configuration.originator.clone(),
        ));
        thread_extension_init.insert(Arc::clone(&models_manager));
        // Publish the already resolved model before extensions make startup decisions.
        // Turn construction refreshes this attachment when the selected model changes.
        thread_extension_init.insert(Arc::unwrap_or_clone(model_info.model));
        let tool_policy = thread_extension_init
            .get::<codex_extension_api::ToolPolicy>()
            .unwrap_or_else(|| {
                // Older reviewer rollouts predate the explicit startup policy.
                if crate::guardian::is_basic_session_source(&session_configuration.session_source) {
                    Arc::new(codex_guardian_reviewer::reviewer_tool_policy())
                } else {
                    Arc::default()
                }
            });
        let mcp_thread_init = thread_extension_init.clone();
        let thread_extension_data = codex_extension_api::ExtensionData::new_with_init(
            thread_id.to_string(),
            thread_extension_init,
        );
        crate::agent::turn_metrics::register_thread(
            &thread_extension_data,
            &session_source,
            &initial_history,
        );
        if let Some(required) = &required_cyber_access_programs {
            thread_extension_data.insert(
                crate::cyber_access_program::RequiredCyberAccessProgramsSnapshot(Arc::clone(
                    required,
                )),
            );
        }
        let guardian_evidence = Arc::new(crate::context::GuardianReviewEvidence::new(
            config.guardian_async_context_budgeting(),
        ));
        thread_extension_data.insert_arc(Arc::clone(&guardian_evidence));
        // Kick off independent async setup tasks in parallel to reduce startup latency.
        //
        // - initialize thread persistence with new or resumed session info
        // - perform default shell discovery
        // - load history metadata (skipped for subagents)
        let persistence_auth = futures::FutureExt::shared(auth_manager.auth());
        let mcp_auth = persistence_auth.clone();
        let thread_persistence_fut = async {
            if config.ephemeral {
                Ok::<_, anyhow::Error>((None, LiveThreadInitGuard::new(/*live_thread*/ None), None))
            } else {
                let mut local_guard = LiveThreadInitGuard::default();
                let mut resume_context = None;
                let mut managed = startup
                    .as_deref()
                    .map(startup::SessionStartup::begin_persistence);
                let guard = match &mut managed {
                    Some(persistence) => &mut persistence.guard,
                    None => &mut local_guard,
                };
                let live_thread = match &initial_history {
                    InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
                        let ids = new_thread_ids.as_ref().ok_or_else(|| {
                            anyhow::anyhow!("new thread missing its initial window")
                        })?;
                        let auth = persistence_auth.await;
                        let (history_base, last_inherited_turn_id, inherited_history_visibility) =
                            match &fork_persistence {
                                ForkPersistence::Copied | ForkPersistence::CopiedDeferred => {
                                    (None, None, InheritedHistoryVisibility::Full)
                                }
                                ForkPersistence::Referenced {
                                    history_base,
                                    last_inherited_turn_id,
                                    inherited_history_visibility,
                                    ..
                                } => (
                                    *history_base,
                                    last_inherited_turn_id.clone(),
                                    *inherited_history_visibility,
                                ),
                            };
                        let params = CreateThreadParams {
                            attached_thread,
                            creator_user_id: auth.as_ref().and_then(CodexAuth::get_chatgpt_user_id),
                            creator_account_id: auth.as_ref().and_then(CodexAuth::get_account_id),
                            session_id,
                            thread_id,
                            extra_config: config.extra_config.clone(),
                            forked_from_id,
                            parent_thread_id,
                            source: session_source,
                            thread_source: session_configuration.thread_source.clone(),
                            originator: session_configuration.originator.clone(),
                            base_instructions: BaseInstructions {
                                text: session_configuration.base_instructions.clone(),
                                provenance: base_instructions_provenance.clone(),
                            },
                            dynamic_tools: session_configuration.dynamic_tools.to_vec(),
                            selected_capability_roots: selected_capability_roots.clone(),
                            multi_agent_version: initial_multi_agent_version,
                            short_environment_ids: model_id_mapping.short_environment_ids(),
                            history_mode: session_configuration.history_mode,
                            history_base,
                            last_inherited_turn_id,
                            inherited_history_visibility,
                            subagent_history_start_ordinal: None,
                            initial_window_id: ids.initial_window_id.clone(),
                            runtime_workspace_roots: Some(config.workspace_roots.clone()),
                            metadata: config.thread_persistence_metadata(),
                        };
                        if is_paginated_subagent
                            && matches!(
                                &fork_persistence,
                                ForkPersistence::Copied | ForkPersistence::CopiedDeferred
                            )
                            && let InitialHistory::Forked(items) = &initial_history
                        {
                            LiveThread::create_with_inherited_model_context(
                                Arc::clone(&thread_store),
                                params,
                                items,
                                create_preparation,
                                guard,
                            )
                            .await?
                        } else {
                            match create_preparation {
                                Some(preparation) => {
                                    guard
                                        .acquire(LiveThread::create_with_preparation(
                                            Arc::clone(&thread_store),
                                            params,
                                            preparation,
                                        ))
                                        .await?
                                }
                                None => {
                                    guard
                                        .acquire(LiveThread::create(
                                            Arc::clone(&thread_store),
                                            params,
                                        ))
                                        .await?
                                }
                            }
                        }
                    }
                    InitialHistory::Resumed(resumed_history) => {
                        let params = ResumeThreadParams {
                            history_revision: resumed_history.history_revision.clone(),
                            thread_id: resumed_history.conversation_id,
                            rollout_path: resumed_history.rollout_path.clone(),
                            history: Some(resumed_history.history.clone()),
                            include_archived: true,
                            metadata: config.thread_persistence_metadata(),
                        };
                        let store = Arc::clone(&thread_store);
                        let history_mode = session_configuration.history_mode;
                        let (context_tx, context_rx) = tokio::sync::oneshot::channel();
                        let live_thread = guard
                            .acquire(async move {
                                let (live_thread, history) = LiveThread::resume(
                                    store,
                                    history_mode,
                                    params,
                                    resume_preparation,
                                )
                                .await?;
                                // Cancellation still leaves the writer with the acquisition guard.
                                let _ = context_tx.send(history);
                                Ok(live_thread)
                            })
                            .await?;
                        resume_context = Some(context_rx.await?);
                        live_thread
                    }
                };
                Ok((Some(live_thread), local_guard, resume_context))
            }
        }
        .instrument(info_span!(
            "session_init.thread_persistence",
            otel.name = "session_init.thread_persistence",
            session_init.ephemeral = config.ephemeral,
        ));
        let state_db_fut = async {
            if config.ephemeral {
                None
            } else if let Some(local_store) =
                thread_store.as_any().downcast_ref::<LocalThreadStore>()
            {
                local_store.state_db().await
            } else {
                None
            }
        }
        .instrument(info_span!(
            "session_init.state_db",
            otel.name = "session_init.state_db",
            session_init.ephemeral = config.ephemeral,
        ));

        let mut mcp_auth_changes = auth_manager.auth_change_receiver();
        let plugins_manager_for_prewarm = Arc::clone(&plugins_manager);
        let config_for_mcp = Arc::clone(&config);
        let mcp_manager_for_mcp = Arc::clone(&mcp_manager);
        let mcp_thread_init_for_startup = &mcp_thread_init;
        let thread_extension_data_for_mcp = &thread_extension_data;
        let mcp_originator = session_configuration.originator.clone();
        let mcp_session_source = session_configuration.session_source.clone();
        let mcp_disabled_plugin_ids = session_configuration.disabled_plugin_ids.clone();
        let auth_and_mcp_fut = async move {
            let auth = mcp_auth.await;
            if isolation != codex_extension_api::SessionIsolation::Explicit
                && config_for_mcp.features.plugin_recommendations_enabled()
            {
                let plugins_config = config_for_mcp.plugins_config_input();
                let auth_for_prewarm = auth.clone();
                // Fetch the catalog while MCP and plugin/skill initialization continue.
                // Context construction still handles filtering and prompt insertion.
                tokio::spawn(async move {
                    plugins_manager_for_prewarm
                        .recommended_plugins_mode_for_config(
                            &plugins_config,
                            auth_for_prewarm.as_ref(),
                        )
                        .await;
                });
            }
            let mcp_projection = mcp_manager_for_mcp
                .runtime_config_for_step(
                    &config_for_mcp,
                    mcp_thread_init_for_startup,
                    thread_extension_data_for_mcp,
                    McpThreadIdentity {
                        auth_changed: false,
                        session_source: &mcp_session_source,
                        originator: &mcp_originator,
                        disabled_plugin_ids: &mcp_disabled_plugin_ids,
                        environments: McpEnvironmentScope::Selected(environment_selections),
                    },
                    /*ready_selected_capability_roots*/ Vec::new(),
                    /*resolved_roots*/ &[],
                    /*executor_capability_discovery*/ None,
                    /*executor_capability_discovery_v2*/ None,
                )
                .await;
            (auth, mcp_projection)
        }
        .instrument(info_span!(
            "session_init.auth_mcp",
            otel.name = "session_init.auth_mcp",
        ));

        // Join all independent futures.
        let (thread_persistence_result, state_db_ctx, (auth, mcp_projection)) =
            tokio::join!(thread_persistence_fut, state_db_fut, auth_and_mcp_fut);

        let (live_thread, mut live_thread_init, resume_context) = thread_persistence_result
            .map_err(|e| {
                error!("failed to initialize thread persistence: {e:#}");
                e
            })?;
        let retention = session_configuration
            .guardian_retention
            .map(|policy| codex_history::MessageRetention { thread_id, policy });
        // Keep the large initialization future out of callers' stack frames.
        let session_result: anyhow::Result<Arc<Self>> = Box::pin(async {
            // Only an independent fork copies assignments into a new session.
            let model_id_mapping = if model_id_mapping.session_id() == session_id {
                model_id_mapping
            } else {
                let store = super::model_id_mapping::store(thread_store.as_ref(), config.ephemeral)?;
                let mapping = model_id_mapping.fork(session_id, store).await.map_err(|err| {
                    anyhow::anyhow!("failed to copy session model IDs for fork: {err:#}")
                })?;
                Arc::new(mapping)
            };
            if let InitialHistory::Resumed(resumed) = &mut initial_history {
                if let Some(history) = resume_context {
                    // The store can refresh the history while acquiring the rollout writer.
                    if let Some(session_id) = required_resume_session_id
                        && !Arc::ptr_eq(&history, &resumed.history)
                    {
                        local_agent_runtime
                            .control(session_id)
                            .ensure_resume_history_in_session(thread_id, &history, session_id)
                            .await?;
                    }
                    resumed.history = history;
                    resumed.history_revision = None;
                }
                // Refresh after acquiring the writer, before startup prewarm can capture a step.
                if model_id_mapping.short_environment_ids() {
                    model_id_mapping.refresh_environment_ids().await?;
                }
                let version = initial_multi_agent_version
                    .unwrap_or_else(|| config.multi_agent_version_from_features());
                crate::agent::sanitize_referenced_agent_fork(
                    resumed.conversation_id,
                    &mut resumed.history,
                    version,
                )?;
            }
            let codex_history::InitialContextIds {
                context_ids,
                initial_window_id,
            } = new_thread_ids.unwrap_or_else(|| prepare_ids(&initial_history));
            let initial_auto_compact_window_ids = crate::state::AutoCompactWindowIds::new_initial(initial_window_id);
            let rollout_path = if let Some(live_thread) = live_thread.as_ref() {
                live_thread.local_rollout_path().await?
            } else {
                None
            };
            let trace_agent_path = session_configuration
                .session_source
                .get_agent_path()
                .unwrap_or_else(codex_protocol::AgentPath::root);
            let trace_task_name =
                (!trace_agent_path.is_root()).then(|| trace_agent_path.name().to_string());
            let trace_metadata = ThreadStartedTraceMetadata {
                thread_id: thread_id.to_string(),
                agent_path: trace_agent_path.to_string(),
                task_name: trace_task_name,
                nickname: session_configuration.session_source.get_nickname(),
                agent_role: session_configuration.session_source.get_agent_role(),
                session_source: session_configuration.session_source.clone(),
                cwd: session_configuration.cwd().to_path_buf(),
                rollout_path: rollout_path.clone(),
                model: session_configuration
                    .step_settings
                    .collaboration_mode
                    .model()
                    .to_string(),
                provider_name: config.model_provider_id.clone(),
                approval_policy: session_configuration
                    .step_settings
                    .approval_policy
                    .value()
                    .to_string(),
                permissions_profile: session_configuration
                    .materialized_permission_profile(environment_selections)
                    .legacy_sandbox_policy_label(session_configuration.cwd())
                    .to_string(),
            };
            let mut post_session_configured_events = Vec::<Event>::new();

            for usage in config.features.legacy_feature_usages() {
                post_session_configured_events.push(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::DeprecationNotice(DeprecationNoticeEvent {
                        summary: usage.summary.clone(),
                        details: usage.details.clone(),
                    }),
                });
            }
            for message in &config.startup_warnings {
                post_session_configured_events.push(Event {
                    id: "".to_owned(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: message.clone(),
                    }),
                });
            }
            let effective_config = config.config_layer_stack.effective_config();
            let config_path = config.codex_home.join(CONFIG_TOML_FILE);
            if let Some(event) = unstable_features_warning_event(
                effective_config
                    .get("features")
                    .and_then(TomlValue::as_table),
                config.suppress_unstable_features_warning,
                &config.features,
                &config_path.display().to_string(),
            ) {
                post_session_configured_events.push(event);
            }
            let telemetry_auth = auth.as_ref();
            let auth_mode = telemetry_auth
                .map(CodexAuth::auth_mode)
                .map(TelemetryAuthMode::from);
            let account_id = telemetry_auth.and_then(CodexAuth::get_account_id);
            let account_email = telemetry_auth.and_then(CodexAuth::get_account_email);
            let originator = session_configuration.originator.clone();
            let terminal_type = user_agent();
            let session_model = session_configuration
                .step_settings
                .collaboration_mode
                .model()
                .to_string();
            let auth_env_telemetry = collect_auth_env_telemetry(
                session_configuration.provider.info(),
                auth_manager.codex_api_key_env_enabled(),
            );
            let mut session_telemetry = SessionTelemetry::new(
                thread_id,
                session_model.as_str(),
                session_model.as_str(),
                account_id.clone(),
                account_email.clone(),
                auth_mode,
                originator.clone(),
                config.otel.log_user_prompt,
                terminal_type.clone(),
                session_configuration.session_source.clone(),
            )
            .with_auth_env(auth_env_telemetry.to_otel_metadata())
            .with_product_sku(config.apps_mcp_product_sku.as_deref())
            .with_user_id(telemetry_auth.and_then(CodexAuth::get_chatgpt_user_id))
            .with_tool_result_log_config(config.otel.tool_result);
            if !config.otel.log_sse_deltas {
                session_telemetry = session_telemetry.without_sse_delta_logs();
            }
            if let Some(metrics) = thread_extension_data.get::<codex_otel::MetricsClient>() {
                session_telemetry = session_telemetry.with_metrics(metrics.as_ref().clone());
            }
            if let Some(service_name) = session_configuration.metrics_service_name.as_deref() {
                session_telemetry = session_telemetry.with_metrics_service_name(service_name);
            }
            let network_proxy_audit_metadata = NetworkProxyAuditMetadata {
                conversation_id: Some(thread_id.to_string()),
                app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                user_account_id: account_id,
                auth_mode: auth_mode.map(|mode| mode.to_string()),
                originator: Some(originator),
                user_email: account_email,
                terminal_type: Some(terminal_type),
                model: Some(session_model.clone()),
                slug: Some(session_model),
            };
            crate::config::emit_session_start_metrics(config.as_ref(), &session_telemetry);
            let is_worktree = session_configuration
                .cwd()
                .canonicalize()
                .ok()
                .and_then(|cwd| {
                    codex_git_utils::repository_identity(&cwd).and_then(|_| {
                        get_git_repo_root(&cwd).map(|root| root.join(".git").is_file())
                    })
                });
            let is_worktree_tag = match is_worktree {
                Some(true) => "true",
                Some(false) => "false",
                None => "unknown",
            };
            let is_git_tag = if get_git_repo_root(session_configuration.cwd()).is_some() {
                "true"
            } else {
                "false"
            };
            session_telemetry.counter(
                THREAD_STARTED_METRIC,
                /*inc*/ 1,
                &[("is_git", is_git_tag), ("is_worktree", is_worktree_tag)],
            );

            let mcp_server_names =
                codex_mcp::effective_mcp_servers(&mcp_projection.config, auth.as_ref())
                    .into_iter()
                    .filter_map(|(key, server)| server.enabled().then(|| key.name().to_owned()))
                    .collect::<Vec<_>>();
            session_telemetry.conversation_starts(
                config.model_provider.name.as_str(),
                session_configuration
                    .step_settings
                    .collaboration_mode
                    .reasoning_effort(),
                config
                    .model_reasoning_summary
                    .unwrap_or(ReasoningSummaryConfig::Auto),
                config.model_context_window,
                config.model_auto_compact_token_limit,
                config.permissions.approval_policy.value(),
                &config.permissions.effective_permission_profile(),
                session_configuration.cwd().as_path(),
                mcp_server_names.iter().map(String::as_str).collect(),
                &crate::config::legacy_multi_agent_disabled_sources(&config.config_layer_stack),
            );

            let default_shell = match session_configuration.user_shell_override.clone() {
                Some(shell) => shell,
                None => tokio::task::spawn_blocking(shell::default_user_shell).await?,
            };
            let credential_broker_available = (config.features.enabled(Feature::NetworkProxy)
                || config.features.enabled(Feature::CredentialMasking))
                && config
                    .config_layer_stack
                    .requirements()
                    .network
                    .as_ref()
                    .is_none_or(|network| network.value.enabled != Some(false));
            let credential_broker_configured = credential_broker_available
                && (config.features.enabled(Feature::CredentialMasking)
                    || effective_config
                        .get("features")
                        .and_then(|features| features.get("network_proxy"))
                        .and_then(|network_proxy| network_proxy.get("credential_broker"))
                        .and_then(TomlValue::as_bool)
                        .unwrap_or(false));
            let credential_broker_active = credential_broker_configured
                && config
                    .permissions
                    .network
                    .as_ref()
                    .is_some_and(crate::config::NetworkProxySpec::credential_broker_enabled);
            let prefer_executor_shell_snapshots = config.features.enabled(Feature::ShellSnapshotV2)
                && config.features.enabled(Feature::ShellTool)
                && config.features.enabled(Feature::UnifiedExec);
            let use_executor_shell_snapshots =
                prefer_executor_shell_snapshots && !credential_broker_active;
            let shell_snapshot = if config.features.enabled(Feature::ShellSnapshot)
                && (!use_executor_shell_snapshots || credential_broker_available)
            {
                let snapshot_credential_broker = credential_broker_available.then(|| {
                    let state = if credential_broker_active {
                        SnapshotCredentialBrokerState::Starting
                    } else {
                        SnapshotCredentialBrokerState::Inactive
                    };
                    watch::channel(state).0
                });
                ShellSnapshot::new(
                    config.codex_home.clone(),
                    thread_id,
                    session_telemetry.clone(),
                    state_db_ctx.clone(),
                    snapshot_credential_broker,
                    prefer_executor_shell_snapshots,
                )
            } else {
                ShellSnapshot::disabled()
            };
            let inherited_environments = inherited_environments.unwrap_or_default();
            let executor_discovery = (!skip_executor_capability_discovery
                && config.features.enabled(Feature::ExecutorCapabilityDiscoveryV2))
            .then(|| {
                super::ExecutorDiscoveryPrewarm::new(
                    &config,
                    thread_extension_data.get_or_init(|| {
                        ExecutorCapabilityDiscoveryV2Cache::with_telemetry(session_telemetry.clone())
                    }),
                )
            });
            let turn_environments = Arc::new(ThreadEnvironments::from_selections(
                environment_manager,
                default_shell.clone(),
                session_configuration.environment_defaults(),
                shell_snapshot,
                environment_selections,
                inherited_environments,
                config.features.enabled(Feature::DeferredExecutor),
                executor_discovery,
            ));
            let configured_environments = turn_environments.configured_snapshot_now();
            session_configuration.environments = configured_environments.all_selections();
            let resolved_environments = turn_environments
                .resolve_snapshot(configured_environments)
                .await;
            let agents_md_manager = Arc::new(AgentsMdManager::new(instructions));
            // Keep discovery's future out of the large embedded startup/resume frame.
            let plugin_skill_warmup = Box::pin(warm_plugins_and_skills_for_session_init(
                Arc::clone(&config),
                Arc::clone(&plugins_manager),
                Arc::clone(&skills_service),
                &resolved_environments,
                extensions.as_ref(),
                &session_configuration.session_source,
                isolation,
            ))
            .instrument(info_span!(
                "session_init.plugin_skill_warmup",
                otel.name = "session_init.plugin_skill_warmup",
            ));
            let thread_name_lookup = async {
                if config.ephemeral && !matches!(&initial_history, InitialHistory::Resumed(_)) {
                    None
                } else {
                    thread_title_from_thread_store(live_thread.as_ref(), &thread_store, thread_id)
                        .await
                }
            }
            .instrument(info_span!(
                "session_init.thread_name_lookup",
                otel.name = "session_init.thread_name_lookup",
            ));
            // A stalled instruction read can also block skill discovery on the same executor.
            let (instruction_warnings, plugin_skill_errors, thread_name) = tokio::try_join!(
                // TODO(anp): Present AGENTS.md discovery errors more clearly to the user.
                agents_md_manager
                    .refresh(config.as_ref(), &resolved_environments)
                    .map(|(result, warnings)| result.map(|_| warnings)),
                plugin_skill_warmup.map(Ok),
                thread_name_lookup.map(Ok),
            )?;
            post_session_configured_events.extend(instruction_warnings.into_iter().map(
                |message| Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::Warning(WarningEvent { message }),
                },
            ));
            for err in &plugin_skill_errors {
                error!(
                    "failed to load skill {}: {}",
                    err.path.display(),
                    err.message
                );
            }
            session_configuration.thread_name = thread_name.clone();
            let mut state = SessionState::new_with_auto_compact_window_ids(
                session_configuration.clone(),
                initial_auto_compact_window_ids.clone(),
                ContextManager::for_session(
                    session_configuration.root_capabilities_restricted,
                    &config.features,
                    config.guardian_reuses_parent_compaction(),
                    config.guardian_context_budgeting(),
                    context_ids.clone(),
                    retention,
                ),
            );
            state
                .history
                .attach_guardian_evidence_changes(Arc::downgrade(&guardian_evidence));
            if matches!(initial_history, InitialHistory::Resumed(_)) {
                state.persisted_dynamic_tools = initial_history
                    .get_dynamic_tools()
                    .unwrap_or_default()
                    .into();
                if state.session_configuration.dynamic_tools.is_empty() {
                    state.session_configuration.dynamic_tools =
                        Arc::clone(&state.persisted_dynamic_tools);
                }
            }
            state.base_instructions_provenance = base_instructions_provenance.clone();
            // Restore a provided effort baseline before startup prewarm can establish a new one.
            if let Some(pin) = thread_extension_data.remove::<ReasoningEffortPin>() {
                state.reasoning_effort_pin = pin.as_ref().clone();
            } else if matches!(initial_history, InitialHistory::New | InitialHistory::Cleared)
                || (matches!(initial_history, InitialHistory::Forked(_))
                    && (session_configuration.session_source.parent_thread_id().is_some()
                        || inherited_session_id.is_some()))
            {
                state.reasoning_effort_pin = ReasoningEffortPin::UseFirstRequest;
            }
            state.active_disabled_plugin_ids = session_configuration.disabled_plugin_ids.clone();
            let managed_network_requirements_configured =
                config.config_layer_stack.requirements().network.is_some();
            let managed_network_requirements_enabled =
                config.managed_network_requirements_enabled();
            let network_approval = Arc::new(NetworkApprovalService::default());
            // The managed proxy can call back into core for allowlist-miss decisions.
            let network_policy_decider_session = if managed_network_requirements_configured {
                config
                    .permissions
                    .network
                    .as_ref()
                    .map(|_| Arc::new(RwLock::new(std::sync::Weak::<Session>::new())))
            } else {
                None
            };
            let network_policy_decider =
                network_policy_decider_session
                    .as_ref()
                    .map(|network_policy_decider_session| {
                        build_network_policy_decider(
                            Arc::clone(&network_approval),
                            Arc::clone(network_policy_decider_session),
                        )
                    });
            let (network_proxy, session_network_proxy) = if let Some(spec) = config
                .permissions
                .network
                .as_ref()
                .filter(|spec| spec.enabled())
            {
                let current_exec_policy = exec_policy.current();
                let (network_proxy, session_network_proxy) = Self::start_managed_network_proxy(
                    spec,
                    current_exec_policy.as_ref(),
                    config.permissions.permission_profile(),
                    network_proxy_hosting,
                    config.effective_local_windows_sandbox_type(),
                    network_policy_decider.as_ref().map(Arc::clone),
                    (network_proxy_hosting == crate::NetworkProxyHosting::Local)
                        .then(|| build_blocked_request_observer(Arc::clone(&network_approval))),
                    managed_network_requirements_configured,
                    network_proxy_audit_metadata.clone(),
                )
                .instrument(info_span!(
                    "session_init.network_proxy",
                    otel.name = "session_init.network_proxy",
                    session_init.managed_network_requirements_enabled =
                        managed_network_requirements_enabled,
                ))
                .await?;
                (Some(network_proxy), session_network_proxy)
            } else {
                (None, None)
            };
            if let Some(network_proxy) = network_proxy.as_ref()
                && config
                    .permissions
                    .network
                    .as_ref()
                    .is_some_and(crate::config::NetworkProxySpec::credential_broker_enabled)
            {
                turn_environments.set_snapshot_credential_broker(
                    SnapshotCredentialBrokerState::for_proxy(network_proxy.proxy()),
                );
            }

            // Hooks and extensions share one stable thread-owned MCP runtime handle.
            let mcp_runtime = Arc::new(McpRuntime::empty(
                mcp_projection.config.prefix_mcp_tool_names,
            ));
            let hooks_config = build_hooks_config(
                &config,
                isolation,
                plugins_manager.as_ref(),
                resolved_environments.single_local_environment(),
                &session_configuration.disabled_plugin_ids,
            )
            .await;
            let hook_mcp_executor = Arc::new(CoreHookMcpExecutor {
                runtime: Arc::clone(&mcp_runtime),
                thread_id,
                session: OnceLock::new(),
            });
            if isolation == codex_extension_api::SessionIsolation::Explicit {
                hooks_config.validate_explicit_enablement(config.features.required_value(Feature::CodexHooks))?;
            }
            let (hooks, async_hook_results) = Hooks::new(
                hooks_config,
                thread_id,
                hook_mcp_executor.clone(),
            )?;
            if isolation == codex_extension_api::SessionIsolation::Explicit {
                if tool_policy.dynamic_tools_only {
                    validate_hooks_for_fixed_tools(&hooks, &tool_policy, &session_configuration.dynamic_tools)?;
                } else {
                    hooks.validate_explicit_session(/*tool_names*/ None)?;
                }
            }
            for warning in hooks.startup_warnings() {
                post_session_configured_events.push(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: warning.clone(),
                    }),
                });
            }

            let analytics_events_client = if config.analytics_enabled == Some(false) {
                if let Some(client) = &analytics_events_client {
                    client.update_thread_product_sku(thread_id, ThreadProductUpdate::Clear);
                }
                AnalyticsEventsClient::disabled()
            } else {
                analytics_events_client.unwrap_or_else(|| {
                    let api_key_headers = if codex_model_provider::provider_uses_first_party_auth_path(
                        &config.model_provider,
                    ) {
                        match config.model_provider.build_header_map() {
                            Ok(headers) => headers,
                            Err(error) => {
                                tracing::warn!(%error, "failed to resolve analytics resource selectors");
                                return AnalyticsEventsClient::disabled();
                            }
                        }
                    } else {
                        Default::default()
                    };
                    AnalyticsEventsClient::new_with_runtime(
                        Arc::clone(&auth_manager),
                        config.chatgpt_backend_url(),
                        config.analytics_enabled,
                        config
                            .features
                            .enabled(Feature::RuntimeAgentInstances)
                            .then(|| (Arc::clone(&runtime_auth), config.runtime_auth_mode)),
                        api_key_headers,
                    )
                })
            };
            analytics_events_client.update_thread_product_sku(
                thread_id,
                match &config.apps_mcp_product_sku {
                    Some(product) => ThreadProductUpdate::Set(product.clone()),
                    None => ThreadProductUpdate::Clear,
                },
            );
            for item in initial_history.get_rollout_items() {
                match item {
                    RolloutItem::Compacted(compacted) => {
                        if let Some(checkpoint) = &compacted.mcp_resource_origins {
                            mcp_runtime.restore_resource_origin_checkpoint(checkpoint);
                        }
                    }
                    RolloutItem::EventMsg { event, .. } => {
                        mcp_runtime.observe_event(event);
                    }
                    RolloutItem::WorldState(state) => {
                        crate::context::world_state::ModelIds::validate(state, &model_id_mapping)?;
                    }
                    RolloutItem::DynamicToolsUpdated { .. }
                    | RolloutItem::SessionMeta(_)
                    | RolloutItem::ResponseItem(_)
                    | RolloutItem::InterAgentCommunication(_)
                    | RolloutItem::InterAgentCommunicationMetadata { .. }
                    | RolloutItem::TurnContext(_)
                    | RolloutItem::RealtimeItem(_)
                    | RolloutItem::TokenUsageRecord(_)
                    | RolloutItem::RetainedContext(_)
                    | RolloutItem::SecurityRiskScore(_) => {}
                }
            }
            let session_extension_data =
                codex_extension_api::ExtensionData::new(session_id.to_string());
            session_extension_data.insert(analytics_events_client.clone());
            session_extension_data.insert(session_telemetry.clone());
            let mcp_resource_client = Arc::new(McpResourceClient::new(Arc::clone(&mcp_runtime)));
            let extension_metrics =
                extension_metrics::from_session_telemetry(session_telemetry.clone());
            let workspace_routing =
                thread_extension_data.get_or_init(|| config.workspace_routing_context());
            for contributor in extensions.thread_lifecycle_contributors() {
                contributor
                    .on_thread_start(codex_extension_api::ThreadStartInput {
                        config: config.as_ref(),
                        session_source: &session_configuration.session_source,
                        persistent_thread_state_available: state_db_ctx.is_some(),
                        environments: environment_selections,
                        mcp_resource_client: Some(Arc::clone(&mcp_resource_client)),
                        extension_metrics: Some(Arc::clone(&extension_metrics)),
                        session_store: &session_extension_data,
                        thread_store: &thread_extension_data,
                    })
                    .await;
            }

            let reporter = thread_extension_data
                .get::<Arc<dyn AgentTurnOutcomeReporter>>()
                .map(|reporter| Arc::clone(reporter.as_ref()));
            // The turn's resolved version determines whether it publishes a native result.
            let local_durable = live_thread.is_some() && !has_provided_agent_control;
            let outcome_reporting =
                (reporter.is_some() || local_durable).then(|| AgentOutcomeReporting {
                    reporter,
                    handoffs: TaskTracker::new(),
                });
            let (agent_runtime, mut startup_error) =
                match AgentRuntimeServices::from_extensions(&thread_extension_data) {
                    Ok(runtime) => (runtime, None),
                    // This placeholder is used only for teardown, before the session is published.
                    Err(err) => (AgentRuntimeServices::Controller, Some(err)),
                };
            let mut local_agent_runtime = local_agent_runtime;
            let mut account = crate::rollout_budget::ThreadBudgetAccount::Shared(Arc::clone(
                &local_agent_runtime.rollout_budget,
            ));
            if startup_error.is_none() && matches!(&agent_runtime, AgentRuntimeServices::Controller) {
                if let Some(native) = agent_control.native_rollout_budget() {
                    local_agent_runtime.rollout_budget = Arc::clone(&native);
                    account = crate::rollout_budget::ThreadBudgetAccount::Native(native);
                }
            }
            let budget_policy = crate::rollout_budget::ThreadBudgetPolicy::new(
                account,
            )
            .unwrap_or_else(|err| {
                startup_error = Some(err);
                // Teardown needs a session. Its empty policy is never published.
                Default::default()
            });
            state.shared_service_tier_pending = parent_thread_id.is_none()
                && match &agent_runtime {
                    AgentRuntimeServices::Controller => has_provided_agent_control,
                    AgentRuntimeServices::Host(services) => {
                        session_id == SessionId::from(thread_id) && services.service_tier.is_some()
                    }
                };
            let executed_tool_calls =
                crate::state::ExecutedToolCalls::new(&config.features, &initial_history);
            // Ephemeral title requests use request-level effort even when managed settings
            // enable overrides. The client-supplied tag selects cache behavior, not permissions.
            let title_request = config.ephemeral
                && matches!(
                    session_configuration.thread_source.as_ref(),
                    Some(ThreadSource::Feature(feature)) if feature == "thread_title"
                );
            let reasoning_effort_override_enabled =
                config.features.enabled(Feature::ReasoningEffortOverride) && !title_request;
            let model_client = ModelClient::new(
                Arc::clone(&session_configuration.provider),
                if config.features.enabled(Feature::UseAgentIdentity) {
                    AgentIdentityAuthPolicy::ChatGptAuth
                } else {
                    AgentIdentityAuthPolicy::JwtOnly
                },
                thread_id,
                context_ids.clone(),
                session_configuration.session_source.clone(),
                session_configuration.originator.clone(),
                config.model_verbosity,
                config.features.enabled(Feature::ContentItemKinds),
                reasoning_effort_override_enabled,
                config.features.enabled(Feature::EnableRequestCompression),
                config.features.enabled(Feature::RuntimeMetrics)
                    || config.features.enabled(Feature::CriticalPathTiming),
                Self::build_model_client_beta_features_header(config.as_ref()),
                /*concurrent_reasoning_summaries_enabled*/
                config
                    .features
                    .enabled(Feature::ConcurrentReasoningSummaries),
                config.features.enabled(Feature::OutputTokenReplay),
                attestation_provider.clone(),
                thread_extension_data
                    .get::<crate::guardian::GuardianReviewerInference>()
                    .map_or_else(
                        || config.http_client_factory(),
                        |inference| inference.0.http_client_factory.clone(),
                    ),
                workspace_routing.as_ref().clone(),
                extensions.model_request_contributors().to_vec(),
            )
            .with_guardian_reply_rendering(
                thread_extension_data
                    .get::<crate::client::QuoteGuardianReplies>()
                    .is_some(),
            )
            .with_budget_policy(budget_policy.clone())
            .with_executed_tool_calls(executed_tool_calls.clone())
            .with_restored_history(matches!(
                &initial_history,
                InitialHistory::Resumed(_) | InitialHistory::Forked(_)
            ))
            .with_session_context(
                prompt_cache_key,
                crate::guardian::prompt_cache_key_override_for_review_session(
                    &session_configuration.session_source,
                    session_configuration.parent_thread_id,
                )
                .or_else(|| ephemeral_fork_source.map(|source| source.to_string())),
                tx_event.clone(),
                &thread_extension_data,
                crate::cyber_access_program::SessionPolicy::for_session(
                    &config,
                    &session_configuration.session_source,
                    isolation,
                    &models_manager,
                ),
                required_cyber_access_programs,
            );
            // Once tracing starts, startup cleanup must own the session before the next await.
            let rollout_thread_trace = if matches!(
                session_configuration.session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
            ) {
                // Spawned child threads are part of their root rollout tree. If the
                // parent had no trace bundle, do not create an orphan child bundle
                // that looks like an independent rollout.
                if matches!(&initial_history, InitialHistory::Resumed(_)) {
                    parent_rollout_thread_trace.resume_child_thread_trace(thread_id.to_string())
                } else {
                    parent_rollout_thread_trace.start_child_thread_trace(trace_metadata)
                }
            } else {
                ThreadTraceContext::start_root(trace_metadata, config.rollout_trace_limits)
            };
            let rollout_thread_trace = rollout_thread_trace.unwrap_or_else(|err| {
                startup_error.get_or_insert_with(|| {
                    CodexErr::Fatal(format!("failed to start rollout recording: {err:#}"))
                });
                ThreadTraceContext::disabled()
            });
            let services = SessionServices {
                // Start with an empty connection set. The initialized set is
                // published after SessionConfigured so MCP events follow it.
                mcp_runtime,
                mcp_handler_cache: Default::default(),
                unified_exec_manager: UnifiedExecProcessManager::new(
                    config.background_terminal_max_timeout,
                ),
                elicitations: crate::elicitation::ElicitationService::new(),
                analytics_events_client,
                hooks: arc_swap::ArcSwap::from_pointee(hooks),
                rollout_thread_trace,
                user_shell: Arc::new(default_shell),
                show_raw_agent_reasoning: config.show_raw_agent_reasoning,
                exec_policy,
                auth_manager: Arc::clone(&auth_manager),
                runtime_auth,
                openai_file_upload_client_pool: if config
                    .features
                    .enabled(Feature::RuntimeAgentInstances)
                    && codex_runtime_agent_instance::is_openai_api_url(&config.chatgpt_base_url)
                {
                    RouteAwareClientPool::new_without_request_logging(
                        config
                            .http_client_factory()
                            .with_sensitive_header_protection(),
                        ClientRouteClass::Api,
                    )
                } else {
                    RouteAwareClientPool::new_without_request_logging(
                        config.http_client_factory(),
                        ClientRouteClass::Api,
                    )
                    .with_legacy_custom_ca_fallback()
                },
                session_telemetry,
                models_manager: Arc::clone(&models_manager),
                git_root_discovery,
                tool_approvals: Mutex::new(ApprovalStore::default()),
                granted_permissions_by_environment_id: Arc::default(),
                runtime_handle: tokio::runtime::Handle::current(),
                skills_service,
                agents_md_manager,
                plugins_manager: Arc::clone(&plugins_manager),
                mcp_manager: Arc::clone(&mcp_manager),
                extensions: Arc::clone(&extensions),
                // TODO(jif): extract session to share between sub-agents
                session_extension_data,
                thread_extension_data,
                selected_capability_roots,
                mcp_thread_init,
                client_mcp_extensions,
                local_agent_runtime,
                budget_policy,
                agent_control,
                network_proxy: arc_swap::ArcSwapOption::from(network_proxy.map(Arc::new)),
                network_proxy_hosting,
                network_proxy_audit_metadata,
                managed_network_requirements_configured,
                network_approval: Arc::clone(&network_approval),
                state_db: state_db_ctx.clone(),
                live_thread: live_thread.clone(),
                image_store,
                thread_store: Arc::clone(&thread_store),
                attestation_provider: attestation_provider.clone(),
                time_provider,
                model_client,
                executed_tool_calls: executed_tool_calls.clone(),
                critical_path_blockers: Default::default(),
                code_mode_service: crate::tools::code_mode::CodeModeService::new(
                    thread_id,
                    Arc::clone(&code_mode_session_provider),
                    &config.code_mode,
                    executed_tool_calls,
                ),
                tool_search_handler_cache: Default::default(),
                model_id_mapping,
                turn_environments: Arc::clone(&turn_environments),
            };
            let (mcp_prewarm_tx, mcp_prewarm_rx) = async_channel::bounded(1);
            let sess = Arc::new(Session {
                thread_id,
                is_resumed: matches!(initial_history, InitialHistory::Resumed(_)),
                context_ids,
                agent_runtime,
                shutting_down: CancellationToken::new(),
                outcome_reporting,
                approval_publications: TaskTracker::new(),
                preserve_review_writes: services
                    .thread_extension_data
                    .get::<PreserveReviewWrites>()
                    .is_some(),
                installation_id,
                tx_event: tx_event.clone(),
                parent_observer_event_tx: OnceLock::new(),
                agent_status,
                state: Mutex::new(state),
                initial_context_publication: Semaphore::new(/*permits*/ 1),
                thread_settings_persistence: Arc::new(Semaphore::new(/*permits*/ 1)),
                code_mode_message_tasks: CodeModeMessageTasks::default(),
                managed_network_proxy_refresh_lock: Semaphore::new(/*permits*/ 1),
                features: config.features.clone(),
                isolation,
                skip_executor_capability_discovery,
                tool_policy,
                windows_sandbox_proxy_settings_mode,
                multi_agent_version,
                mcp_refresh: McpRefresh::new(),
                cloud_catalog_preparation: Default::default(),
                mcp_tool_approval_metadata: Default::default(),
                mcp_elicitation_reviewer_handle: OnceLock::new(),
                mcp_elicitation_lifecycle_handle: OnceLock::new(),
                mcp_prewarm_tx,
                mcp_prewarm_shutdown: CancellationToken::new(),
                mcp_prewarm_task: std::sync::Mutex::new(None),
                conversation: Arc::new(RealtimeConversationManager::new()),
                realtime_history: (session_configuration.history_mode
                    == ThreadHistoryMode::Paginated
                    && services.live_thread.is_some())
                .then(|| Mutex::new(crate::realtime_history::RealtimeHistoryState::default())),
                active_turn: Mutex::new(None),
                async_hook_results,
                input_queue: InputQueue::with_controller(
                    thread_id,
                    Arc::clone(&services.agent_control),
                ),
                services,
                git_enrichment_policy,
                fork_persistence,
                history_initialization,
                forked_from_ordinal_exclusive,
                next_internal_sub_id: AtomicU64::new(0),
            });
            let _ = hook_mcp_executor.session.set(Arc::downgrade(&sess));
            if let Some(startup) = &startup {
                startup.set_session(Arc::clone(&sess));
            }
            if let Some(err) = startup_error {
                if startup.is_none() {
                    super::handlers::shutdown_session_runtime(&sess).await;
                }
                return Err(err.into());
            }
            if let Some(network_policy_decider_session) = network_policy_decider_session {
                let mut guard = network_policy_decider_session.write().await;
                *guard = Arc::downgrade(&sess);
            }
            // Dispatch the SessionConfiguredEvent first and then report any errors.
            let thread_config = sess
                .effective_thread_config_snapshot(
                    &session_configuration,
                    session_configuration.environments.clone(),
                )
                .await;
            let events = std::iter::once(Event {
                id: INITIAL_SUBMIT_ID.to_owned(),
                msg: EventMsg::SessionConfigured(SessionConfiguredEvent {
                    session_id,
                    thread_id,
                    cwd: thread_config.cwd().clone(),
                    forked_from_id: thread_config.forked_from_thread_id,
                    parent_thread_id: thread_config.parent_thread_id,
                    thread_source: thread_config.thread_source,
                    thread_name: session_configuration.thread_name.clone(),
                    model: thread_config.model,
                    model_provider_id: thread_config.model_provider_id,
                    service_tier: thread_config.service_tier,
                    approval_policy: thread_config.approval_policy,
                    approvals_reviewer: thread_config.approvals_reviewer,
                    network_proxy: session_network_proxy.filter(|_| {
                        Self::managed_network_proxy_active_for_permission_profile(
                            &thread_config.permission_profile,
                        )
                    }),
                    permission_profile: thread_config.permission_profile,
                    active_permission_profile: thread_config.active_permission_profile,
                    reasoning_effort: thread_config.reasoning_effort,
                    rollout_path,
                }),
            })
            .chain(post_session_configured_events.into_iter());
            for event in events {
                sess.send_event_raw(event).await;
            }
            turn_environments.activate_configured(tx_event.clone());

            let startup_auth_changed = mcp_auth_changes.has_changed().unwrap_or(false);
            if startup_auth_changed {
                mcp_auth_changes.mark_unchanged();
            }
            let latest_auth = sess.services.auth_manager.auth().await;
            let resolved_environment_selections = resolved_environments.all_selections();
            let mcp_projection = if startup_auth_changed
                || mcp_auth_changes.has_changed().unwrap_or(false)
                || resolved_environment_selections.as_slice() != environment_selections
            {
                sess.services
                    .mcp_manager
                    .runtime_config_for_step(
                        config.as_ref(),
                        &sess.services.mcp_thread_init,
                        &sess.services.thread_extension_data,
                        McpThreadIdentity {
                            auth_changed: !sess
                                .services
                                .mcp_runtime
                                .current_auth_matches(latest_auth.as_ref()),
                            session_source: &session_configuration.session_source,
                            originator: &session_configuration.originator,
                            disabled_plugin_ids: &session_configuration.disabled_plugin_ids,
                            environments: McpEnvironmentScope::Selected(
                                &resolved_environment_selections,
                            ),
                        },
                        /*ready_selected_capability_roots*/ Vec::new(),
                        /*resolved_roots*/ &[],
                        /*executor_capability_discovery*/ None,
                        /*executor_capability_discovery_v2*/ None,
                    )
                    .await
            } else {
                mcp_projection
            };
            // Keep MCP startup's large future out of the surrounding session initialization frame.
            Box::pin(sess.install_initial_mcp_runtime(
                &session_configuration,
                latest_auth,
                mcp_projection,
                &resolved_environments,
            ))
            .await?;
            sess.start_mcp_prewarm_worker(mcp_prewarm_rx, mcp_auth_changes);
            sess.follow_inherited_environment_configurations();
            let (input, history_ready) = if sess.features().enabled(Feature::RestoredHistoryPrewarm)
                && matches!(&initial_history, InitialHistory::Resumed(saved) if !saved.history.is_empty())
            {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                (super::startup_prewarm::PrewarmInput::Restoring(receiver), Some(sender))
            } else {
                (super::startup_prewarm::PrewarmInput::Base, None)
            };
            sess.schedule_startup_prewarm(input).await;
            let session_start_source = match &initial_history {
                InitialHistory::Forked(_) if forked_from_id.is_some() => {
                    codex_hooks::SessionStartSource::Fork
                }
                // `thread/resume` with supplied history uses `Forked` internally
                // without a fork parent, so it should still report `resume`.
                InitialHistory::Resumed(_) | InitialHistory::Forked(_) => {
                    codex_hooks::SessionStartSource::Resume
                }
                InitialHistory::New => codex_hooks::SessionStartSource::Startup,
                InitialHistory::Cleared => codex_hooks::SessionStartSource::Clear,
            };

            // A restricted child can be interrupted before its first turn checkpoints settings.
            if matches!(initial_history, InitialHistory::New) && config.spawn_environment_ids.is_some() {
                sess.checkpoint_thread_settings().await.map_err(|err| {
                    CodexErr::Fatal(format!("failed to persist child environment selection: {err}"))
                })?;
            }

            // record_initial_history can emit events. We record only after the SessionConfiguredEvent is emitted.
            Box::pin(sess.record_initial_history(initial_history)).await;
            Box::pin(sess.record_inherited_items(inherited_items)).await?;
            if restore_fork_window {
                sess.state.lock().await.restore_auto_compact_window(
                    /*window_number*/ 0,
                    initial_auto_compact_window_ids,
                );
            }
            if matches!(&sess.fork_persistence, ForkPersistence::Referenced { .. }) {
                // Keep the source reserved until the child's history reference is durable.
                sess.try_ensure_rollout_materialized(PersistContext::Standard)
                    .await?;
            }
            {
                let mut state = sess.state.lock().await;
                state.queue_pending_session_start_source(session_start_source);
            }
            if let Some(sender) = history_ready {
                let _ = sender.send(sess.clone_history().await);
            }
            Ok(sess)
        })
        .await;
        match session_result {
            Ok(sess) => {
                live_thread_init.commit();
                Ok(sess)
            }
            Err(err) => {
                if let Err(error) = live_thread_init.discard().await {
                    tracing::warn!(
                        "failed to discard thread persistence for failed session init: {error}"
                    );
                }
                Err(err)
            }
        }
    }
}
