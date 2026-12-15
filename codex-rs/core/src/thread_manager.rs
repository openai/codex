mod managed;
mod model_catalog;
mod registry;
mod shared_instructions;
mod shutdown;

pub use registry::GuardianPolicyLoader;
pub use shutdown::AgentTreeShutdown;
pub use shutdown::AgentTreeShutdownFailure;
pub use shutdown::AgentTreeShutdownFailureReason;
pub use shutdown::AgentTreeShutdownReport;
pub use shutdown::LoadedSuspendedAgent;
pub use shutdown::SuspendedAgentTree;
pub(crate) use shutdown::thread_store_error_kind;

use self::registry::ThreadRegistry;
use crate::CodexAppsToolsCache;
use crate::CodexThreadSettingsOverrides;
use crate::agent::AgentStatus;
use crate::agent::LocalAgentControl;
use crate::agent::api::AgentControl;
use crate::agent::control::AgentControlInit;
use crate::agent::host::InheritedSessionId;
use crate::agent::host::ServiceTierAcceptance;
use crate::agents_md_manager::SessionInstructions;
use crate::attestation::AttestationProvider;
use crate::code_mode_host::LocalServerOutputProvider;
use crate::code_mode_host::ProcessOwnedGrpcCodeModeSessionProvider;
use crate::codex_thread::CodexThread;
use crate::config::Config;
use crate::current_time::TimeProvider;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::default_thread_environment_requests;
use crate::exec_policy::ExecPolicyManager;
use crate::exec_policy::InheritedExecPolicy;
use crate::mcp::McpManager;
use crate::rollout::truncation;
use crate::session::ChildServiceTier;
use crate::session::ForkPersistence;
use crate::session::GitEnrichmentPolicy;
use crate::session::INITIAL_SUBMIT_ID;
use crate::session::SessionIo;
use crate::session::SessionSpawnArgs;
use crate::session::resolve_multi_agent_version;
use crate::session::session::Session;
use crate::session::startup::SessionStartup;
use crate::session::startup::SessionStartupGuard;
use crate::tasks::InterruptedTurnHistoryMarker;
use crate::thread_startup_metadata::ThreadStartupMetadata;
use crate::tools::registry::RESERVED_EXTERNAL_TOOL_NAMES;
use codex_agent_graph_store::AgentGraphStore;
use codex_agent_graph_store::LocalAgentGraphStore;
use codex_analytics::AnalyticsEventsClient;
use codex_attachment_store::AttachmentStore;
use codex_attachment_store::InlineAttachmentStore;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::DisabledCodeModeSessionProvider;
use codex_core_plugins::PluginsManager;
use codex_exec_server::EnvironmentManager;
use codex_execpolicy::Policy;
use codex_execpolicy::RequirementsExecPolicy;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::Instructions;
use codex_extension_api::LoadInstructionsFuture;
use codex_extension_api::LoadedUserInstructions;
use codex_extension_api::SessionIsolation;
use codex_extension_api::ThreadInstructionsProvider;
use codex_extension_api::ToolPolicy;
use codex_extension_api::UserInstructionsProvider;
use codex_extension_api::empty_extension_registry;
use codex_features::Feature;
use codex_history::HistoryInitialization;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_history::RolloutItem;
use codex_install_context::InstallContext;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::default_client::CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR;
use codex_login::default_client::originator;
use codex_mcp::ParentMcpBindings;
use codex_model_provider::ModelCatalogFactory;
use codex_model_provider::ProviderAuthContext;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::W3cTraceContext;
use codex_rollout::state_db::StateDbHandle;
use codex_runtime_agent_instance::RuntimeAuthManager;
use codex_skills_extension::HostSkillsService;
use codex_state::SessionModelIdMapping;
use codex_thread_store::InheritedHistoryVisibility;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::MoveThreadToSectionParams;
use codex_thread_store::PreparedFork;
use codex_thread_store::ReadThreadByRolloutPathParams;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::StoredModelContext;
use codex_thread_store::StoredThread;
use codex_thread_store::ThreadMetadataPatch;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreCreatePreparation;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreResumePreparation;
use codex_thread_store::UpdateThreadMetadataParams;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_git_discovery::GitRootDiscovery;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tracing::instrument;
use tracing::warn;

const THREAD_CREATED_CHANNEL_CAPACITY: usize = 1024;

/// Test-only override for enabling thread-manager behaviors used by integration
/// tests.
///
/// In production builds this value should remain at its default (`false`) and
/// must not be toggled.
static FORCE_TEST_THREAD_MANAGER_BEHAVIOR: AtomicBool = AtomicBool::new(false);

type CapturedOps = Vec<(ThreadId, Op)>;
type SharedCapturedOps = Arc<std::sync::Mutex<CapturedOps>>;
pub(crate) type ThreadIdGenerator = Arc<dyn Fn() -> ThreadId + Send + Sync>;
type ChildThreadIdGenerator = Box<dyn Fn(ThreadId) -> ThreadId + Send + Sync>;
type AgentControlFactory =
    Arc<dyn Fn(ThreadId) -> BoxFuture<'static, CodexResult<Arc<dyn AgentControl>>> + Send + Sync>;

// `Op` is intentionally not `Clone`. Thread-manager tests only snapshot the
// small subset of ops they inspect.
fn capture_test_op(op: &Op) -> Option<Op> {
    match op {
        Op::Interrupt => Some(Op::Interrupt),
        Op::InterruptAgent => Some(Op::InterruptAgent),
        Op::InterAgentCommunication {
            communication,
            start_options,
        } => Some(Op::InterAgentCommunication {
            communication: communication.clone(),
            start_options: start_options.clone(),
        }),
        Op::Shutdown => Some(Op::Shutdown),
        _ => None,
    }
}

pub(crate) fn default_thread_id_generator() -> ThreadIdGenerator {
    Arc::new(ThreadId::new)
}

pub(crate) fn set_thread_manager_test_mode_for_tests(enabled: bool) {
    FORCE_TEST_THREAD_MANAGER_BEHAVIOR.store(enabled, Ordering::Relaxed);
}

fn should_use_test_thread_manager_behavior() -> bool {
    FORCE_TEST_THREAD_MANAGER_BEHAVIOR.load(Ordering::Relaxed)
}

struct TempCodexHomeGuard {
    path: PathBuf,
}

impl Drop for TempCodexHomeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Represents a newly created Codex thread (formerly called a conversation), including the first event
/// (which is [`EventMsg::SessionConfigured`]).
pub struct NewThread {
    pub thread_id: ThreadId,
    pub thread: Arc<CodexThread>,
    pub session_configured: SessionConfiguredEvent,
}

/// Describes whether a captured runtime is still registered under its thread ID.
pub enum ThreadRegistration {
    Current,
    Absent,
    Replaced,
}

/// A manager-started runtime's receipt stays committed across unload. A runtime
/// started without a manager has no receipt in its thread extension store.
pub struct ThreadRegistrationReceipt(Arc<AtomicBool>);

impl ThreadRegistrationReceipt {
    pub fn was_registered(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

// TODO(ccunningham): Add an explicit non-interrupting live-turn snapshot once
// core can represent sampling boundaries directly instead of relying on
// whichever items happened to be persisted mid-turn.
//
// Two likely future variants:
// - `TruncateToLastSamplingBoundary` for callers that want a coherent fork from
//   the last stable model boundary without synthesizing an interrupt.
// - `WaitUntilNextSamplingBoundary` (or similar) for callers that prefer to
//   fork after the next sampling boundary rather than interrupting immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkSnapshot {
    /// Fork a committed prefix ending strictly before the nth user message.
    ///
    /// When `n` is within range, this cuts before that 0-based user-message
    /// boundary. When `n` is out of range and the source thread is currently
    /// mid-turn, this instead cuts before the active turn's opening boundary
    /// so the fork drops the unfinished turn suffix. When `n` is out of range
    /// and the source thread is already at a turn boundary, this returns the
    /// full committed history unchanged.
    TruncateBeforeNthUserMessage(usize),

    /// Fork the current persisted history as if the source thread had been
    /// interrupted now.
    ///
    /// If the persisted snapshot ends mid-turn, this appends the same
    /// `<turn_aborted>` marker produced by a real interrupt. If the snapshot is
    /// already at a turn boundary, this returns the current persisted history
    /// unchanged.
    Interrupted,
}

struct ForkHistory {
    snapshot: ForkSnapshot,
    initial_history: InitialHistory,
    persistence: ForkPersistence,
}

/// Preserve legacy `fork_legacy_thread(usize, ...)` callsites by mapping them to the
/// existing truncate-before-nth-user-message snapshot mode.
impl From<usize> for ForkSnapshot {
    fn from(value: usize) -> Self {
        Self::TruncateBeforeNthUserMessage(value)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ThreadShutdownReport {
    pub completed: Vec<ThreadId>,
    pub submit_failed: Vec<ThreadId>,
    pub timed_out: Vec<ThreadId>,
}

enum ShutdownOutcome {
    Complete,
    SubmitFailed,
    TimedOut,
}

type StartupMcpInvalidations = std::sync::Mutex<std::collections::BTreeSet<McpRefreshReason>>;

/// Identifies the cause of an MCP runtime publication in diagnostics and telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum McpRefreshReason {
    AccountAuthReloaded,
    AccountLoggedOut,
    AccountLoginCompleted,
    AccountPluginCacheChanged,
    AccountWorkspaceSwitched,
    AuthChangeNotification,
    CodexAppsToolRefresh,
    CurrentEnvironmentsChanged,
    DisabledPluginSelectionChanged,
    EffectivePluginsChanged,
    EnterpriseAuthDisabled,
    EnvironmentBindingsChanged,
    ExecutorCapabilityDiscoveryRecovered,
    ExecutorCapabilityInventoryChanged,
    ExplicitInvalidation,
    ExplicitServerReconnect,
    ExtensionCatalogChanged,
    HardRefreshCodexAppsTools,
    MarketplaceUpgraded,
    McpConfigReloaded,
    McpOAuthLoginCompleted,
    NonCuratedPluginCacheRefreshed,
    OAuthCredentialsRecovered,
    PluginInstalled,
    PluginOAuthLoginCompleted,
    PluginUninstalled,
    PreviousRefreshUnpublished,
    RemotePluginUninstalled,
    RuntimeAuthChanged,
    SelectedCapabilityRootsChanged,
    ServerStartupFailed,
    SessionMcpInputsChanged,
    SessionPermissionsGranted,
    SkillMcpDependenciesAdded,
    TaskStartedExecutorDiscovery,
    TurnStartContributorPreparedMcp,
    UserConfigFilesReloaded,
    UserConfigReloaded,
    /// Links to the field-level diff logged when the installed plugin cache changed.
    InstalledPluginMetadata(uuid::Uuid),
}

impl McpRefreshReason {
    pub(crate) fn telemetry_label(&self) -> &'static str {
        match self {
            Self::AccountAuthReloaded => "account_auth_reloaded",
            Self::AccountLoggedOut => "account_logged_out",
            Self::AccountLoginCompleted => "account_login_completed",
            Self::AccountPluginCacheChanged => "account_plugin_cache_changed",
            Self::AccountWorkspaceSwitched => "account_workspace_switched",
            Self::AuthChangeNotification => "auth_change_notification",
            Self::CodexAppsToolRefresh => "codex_apps_tool_refresh",
            Self::CurrentEnvironmentsChanged => "current_environments_changed",
            Self::DisabledPluginSelectionChanged => "disabled_plugin_selection_changed",
            Self::EffectivePluginsChanged => "effective_plugins_changed",
            Self::EnterpriseAuthDisabled => "enterprise_auth_disabled",
            Self::EnvironmentBindingsChanged => "environment_bindings_changed",
            Self::ExecutorCapabilityDiscoveryRecovered => "executor_capability_discovery_recovered",
            Self::ExecutorCapabilityInventoryChanged => "executor_capability_inventory_changed",
            Self::ExplicitInvalidation => "explicit_invalidation",
            Self::ExplicitServerReconnect => "explicit_server_reconnect",
            Self::ExtensionCatalogChanged => "extension_catalog_changed",
            Self::HardRefreshCodexAppsTools => "hard_refresh_codex_apps_tools",
            Self::MarketplaceUpgraded => "marketplace_upgraded",
            Self::McpConfigReloaded => "mcp_config_reloaded",
            Self::McpOAuthLoginCompleted => "mcp_oauth_login_completed",
            Self::NonCuratedPluginCacheRefreshed => "non_curated_plugin_cache_refreshed",
            Self::OAuthCredentialsRecovered => "oauth_credentials_recovered",
            Self::PluginInstalled => "plugin_installed",
            Self::PluginOAuthLoginCompleted => "plugin_oauth_login_completed",
            Self::PluginUninstalled => "plugin_uninstalled",
            Self::PreviousRefreshUnpublished => "previous_refresh_unpublished",
            Self::RemotePluginUninstalled => "remote_plugin_uninstalled",
            Self::RuntimeAuthChanged => "runtime_auth_changed",
            Self::SelectedCapabilityRootsChanged => "selected_capability_roots_changed",
            Self::ServerStartupFailed => "server_startup_failed",
            Self::SessionMcpInputsChanged => "session_mcp_inputs_changed",
            Self::SessionPermissionsGranted => "session_permissions_granted",
            Self::SkillMcpDependenciesAdded => "skill_mcp_dependencies_added",
            Self::TaskStartedExecutorDiscovery => "task_started_executor_discovery",
            Self::TurnStartContributorPreparedMcp => "turn_start_contributor_prepared_mcp",
            Self::UserConfigFilesReloaded => "user_config_files_reloaded",
            Self::UserConfigReloaded => "user_config_reloaded",
            Self::InstalledPluginMetadata(_) => "installed_plugin_metadata",
        }
    }
}

/// Where managed network policy can be enforced for threads created by this host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkProxyHosting {
    /// Host a local proxy and support executor-local proxies for remote commands.
    #[default]
    Local,
    /// Keep policy and approvals here, and require the executor to host the proxy.
    ExecutorOnly,
}

/// [`ThreadManager`] is responsible for creating threads and maintaining
/// them in memory.
pub struct ThreadManager {
    state: Arc<ThreadManagerState>,
    _test_codex_home_guard: Option<TempCodexHomeGuard>,
}

/// Captured parent identity for an internal child, including inline parents that
/// do not have a public entry in the thread manager. Authentication and the shared
/// agent budget remain bound to the parent that created this value.
#[derive(Clone)]
pub struct InternalSessionParent {
    pub(crate) thread_id: ThreadId,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) agent_control: AgentControlInit,
    pub(crate) originator: String,
    pub(crate) inherited_instructions: Option<SessionInstructions>,
}

/// Controls the prompt cache key sent on model requests, independently of session identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PromptCacheKey {
    /// Preserve the existing session-derived key, including internal-session and fork routing.
    #[default]
    SessionDerived,
    /// Send the caller's key on every model request in the session.
    Custom(String),
    /// Leave `prompt_cache_key` out of model requests.
    Omit,
}

pub struct StartThreadOptions {
    /// Tool version captured by a host preparing a child on another runtime.
    pub inherited_multi_agent_version: Option<MultiAgentVersion>,
    pub config: Config,
    /// Opt out of root enrollment unless managed policy requires propagation.
    pub prevent_daybreak_program_propagation_enrollment: bool,
    /// Trusted host country for the initial thread settings.
    pub request_country: codex_protocol::RequestCountry,
    /// Request-body cache key policy for this thread and its children. Hosts must reapply it on cold resume.
    pub prompt_cache_key: PromptCacheKey,
    /// Host-owned provider for this root thread's additional instructions.
    ///
    /// Core composes these after the global [`UserInstructionsProvider`]
    /// snapshot and before repository instructions. `None` or blank provider
    /// output clears only the thread contribution. Core retains this provider
    /// and reads it when capturing model-request context. Hosts own fetching
    /// and caching, and must supply a provider again when cold-resuming a thread
    /// or forking an offline source. A live source can supply its applied snapshot
    /// to a fork, but its task-bound provider is never inherited by the new root.
    /// Registration lasts for the live session. Warm resume ignores this option
    /// and reuses the existing provider without loading it; normal model-request
    /// boundaries load its latest instructions.
    pub thread_instructions_provider: Option<Arc<dyn ThreadInstructionsProvider>>,
    pub allow_provider_model_fallback: bool,
    pub initial_history: InitialHistory,
    /// Store-owned state prepared before creating this thread.
    pub create_preparation: Option<ThreadStoreCreatePreparation>,
    /// Store-owned state prepared while loading the resumed history.
    pub resume_preparation: Option<ThreadStoreResumePreparation>,
    /// Parent captured for `start_thread`, including a parent not in the live registry.
    pub internal_parent: Option<InternalSessionParent>,
    pub history_mode: Option<ThreadHistoryMode>,
    pub session_source: Option<SessionSource>,
    pub thread_source: Option<ThreadSource>,
    /// Creation metadata forwarded to storage; never inherited from a fork source.
    pub attached_thread: bool,
    pub dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
    pub metrics_service_name: Option<String>,
    pub parent_trace: Option<W3cTraceContext>,
    pub environments: Option<Vec<TurnEnvironmentRequest>>,
    /// Existing environment bindings captured by an internal caller.
    pub inherited_environments: Option<TurnEnvironmentSnapshot>,
    /// Explicit global instructions carried by an internal caller instead of loading them again.
    pub user_instructions: Option<LoadedUserInstructions>,
    pub thread_extension_init: ExtensionDataInit,
    /// Host-supplied data captured by each new turn. This is not persisted.
    pub turn_extension_init: ExtensionDataInit,
    pub client_mcp_extensions: ClientMcpExtensions,
    /// Thread ID reserved before startup so the caller can associate host-owned state with it.
    pub reserved_thread_id: Option<ThreadId>,
    /// Initial thread-owned plugin selection; omission restores persisted settings.
    pub disabled_plugin_ids: Option<Vec<String>>,
}

/// A private, non-sharing provider also detaches a resumed root from its previous live provider.
struct InheritedThreadInstructions(Instructions);

/// Instructions supplied directly by the host, independent of resolved config.
#[derive(Clone)]
pub struct ExplicitSessionInstructions {
    base: BaseInstructions,
    developer: String,
}

impl ExplicitSessionInstructions {
    pub fn new(base: String, developer: String) -> Self {
        Self {
            base: BaseInstructions {
                text: base,
                provenance: Some(BaseInstructionsProvenance::Custom),
            },
            developer,
        }
    }
}

impl ThreadInstructionsProvider for InheritedThreadInstructions {
    fn load_thread_instructions(&self) -> LoadInstructionsFuture<'_> {
        Box::pin(async {
            LoadedUserInstructions {
                instructions: Some(self.0.clone()),
                warnings: Vec::new(),
            }
        })
    }
}

impl StartThreadOptions {
    fn effective_sources(
        &self,
        default_source: &SessionSource,
    ) -> (SessionSource, Option<ThreadSource>) {
        let (resumed_source, resumed_thread_source) = self
            .initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (default_source.clone(), None));
        (
            self.session_source.clone().unwrap_or(resumed_source),
            self.thread_source.clone().or(resumed_thread_source),
        )
    }

    /// Use the spawning thread's applied text in place of the destination's live thread provider.
    /// An empty text clears the thread contribution. Supply it again on cold resume.
    pub fn set_inherited_thread_instructions(&mut self, instructions: Instructions) {
        self.thread_extension_init
            .insert(InheritedThreadInstructions(instructions));
    }

    /// Supply the host's instructions independently of any resolved local prompts.
    pub fn set_explicit_isolation(&mut self, instructions: ExplicitSessionInstructions) {
        self.thread_extension_init
            .insert(SessionIsolation::Explicit);
        self.thread_extension_init.insert(instructions);
    }

    /// Start from a trusted host's snapshot of a managed-only session's rules and source requirements.
    /// The destination validates compatibility before installing a new, independent manager.
    /// Hosts must reapply both values on cold resume.
    pub fn set_inherited_exec_policy(
        &mut self,
        policy: Arc<Policy>,
        source_requirements: Option<Arc<RequirementsExecPolicy>>,
    ) {
        self.thread_extension_init.insert(InheritedExecPolicy {
            policy,
            source_requirements,
        });
    }

    pub fn new(config: Config) -> Self {
        Self {
            config,
            prevent_daybreak_program_propagation_enrollment: false,
            request_country: codex_protocol::RequestCountry::default(),
            prompt_cache_key: PromptCacheKey::default(),
            thread_instructions_provider: None,
            allow_provider_model_fallback: false,
            initial_history: InitialHistory::New,
            inherited_multi_agent_version: None,
            create_preparation: None,
            resume_preparation: None,
            internal_parent: None,
            history_mode: None,
            session_source: None,
            thread_source: None,
            attached_thread: false,
            dynamic_tools: Vec::new(),
            metrics_service_name: None,
            parent_trace: None,
            environments: None,
            inherited_environments: None,
            user_instructions: None,
            thread_extension_init: ExtensionDataInit::default(),
            turn_extension_init: ExtensionDataInit::default(),
            client_mcp_extensions: ClientMcpExtensions::default(),
            reserved_thread_id: None,
            disabled_plugin_ids: None,
        }
    }
}

#[derive(Clone, Copy)]
enum ThreadReadyNotification {
    Emit,
    // Caller installs cleanup before running ready callbacks.
    Defer,
}

/// Parent dependencies resolved from live Local state or a prepared snapshot.
struct ThreadStartupContext {
    history_initialization: HistoryInitialization,
    instructions: SessionInstructions,
    exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
    multi_agent_version: Option<MultiAgentVersion>,
    parent_rollout_thread_trace: codex_rollout_trace::ThreadTraceContext,
    originator: String,
    attachment_source: Option<ThreadId>,
}

struct PreparedChildOrigin {
    history_initialization: HistoryInitialization,
    originator: String,
    attachment_source: Option<ThreadId>,
}

struct ThreadSpawnRequest {
    child_service_tier: Option<ChildServiceTier>,
    ready_notification: ThreadReadyNotification,
    startup: Option<Arc<crate::session::startup::SessionStartup>>,
    options: StartThreadOptions,
    auth_manager: Arc<AuthManager>,
    inherited_runtime_auth: Option<crate::runtime_auth::RuntimeAuthSlot>,
    agent_control: AgentControlInit,
    parent_thread_id: Option<ThreadId>,
    parent_originator: Option<String>,
    prepared_child: Option<PreparedChildOrigin>,
    forked_from_thread_id: Option<ThreadId>,
    fork_persistence: ForkPersistence,
    inherited_environments: Option<TurnEnvironmentSnapshot>,
    fork_model_id_mapping: Option<Arc<SessionModelIdMapping>>,
    inherited_instructions: Option<SessionInstructions>,
    inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
    user_shell_override: Option<crate::shell::Shell>,
}

impl ThreadSpawnRequest {
    fn apply_startup_policies(&mut self) -> CodexResult<()> {
        let options = &mut self.options;
        let init = &mut options.thread_extension_init;
        let explicit =
            init.get::<SessionIsolation>().as_deref() == Some(&SessionIsolation::Explicit);
        let fixed_tools = init
            .get::<ToolPolicy>()
            .is_some_and(|policy| policy.dynamic_tools_only);
        if (explicit || fixed_tools)
            && (!options.config.ephemeral
                || !matches!(options.initial_history, InitialHistory::New))
        {
            return Err(CodexErr::InvalidRequest(
                "explicit isolation or a fixed dynamic tool catalog requires a fresh ephemeral thread".into(),
            ));
        }
        if explicit {
            if !matches!(options.environments.as_deref(), Some([]))
                || options.inherited_environments.is_some()
                || self.parent_thread_id.is_some()
                || self.forked_from_thread_id.is_some()
                // A fork truncated to zero items can have New history and no source ID.
                || self.inherited_instructions.is_some()
                || init
                    .get::<Vec<codex_protocol::capabilities::SelectedCapabilityRoot>>()
                    .is_some_and(|roots| !roots.is_empty())
                || init
                    .get::<codex_extension_api::IsolatedSessionExtensions<Config>>()
                    .is_some()
            {
                return Err(CodexErr::InvalidRequest(
                    "explicit isolation requires a fresh ephemeral thread without environments, capability roots or inherited settings".into(),
                ));
            }
            let instructions = init
                .remove::<ExplicitSessionInstructions>()
                .ok_or_else(|| {
                    CodexErr::InvalidRequest(
                        "explicit isolation requires base and developer instructions".into(),
                    )
                })?;
            let instructions = Arc::unwrap_or_clone(instructions);
            options.user_instructions = None;
            let config = &mut options.config;
            config.base_instructions = Some(instructions.base.text);
            config.base_instructions_provenance = instructions.base.provenance;
            config.developer_instructions = Some(instructions.developer);
            config.spawn_environment_ids = Some(Vec::new());
            config.project_doc_max_bytes = 0;
            config.include_skill_instructions = false;
            config.include_permissions_instructions = false;
            config.include_environment_context = false;
            config.notify = None;
            config.compact_prompt = None;
            init.insert(crate::McpServersDisabled);
            init.insert(crate::session::SkipExecutorCapabilityDiscovery);
        }
        if fixed_tools {
            for spec in &options.dynamic_tools {
                let codex_protocol::dynamic_tools::DynamicToolSpec::Function(tool) = spec else {
                    return Err(CodexErr::InvalidRequest(
                        "a fixed dynamic tool catalog requires standalone functions".into(),
                    ));
                };
                if RESERVED_EXTERNAL_TOOL_NAMES.contains(&tool.name.as_str()) {
                    return Err(CodexErr::InvalidRequest(
                        "reserved dynamic tool name".into(),
                    ));
                }
                codex_tools::parse_dynamic_tool(tool).map_err(|err| {
                    CodexErr::InvalidRequest(format!(
                        "unsupported input schema for dynamic tool {}: {err}",
                        tool.name
                    ))
                })?;
            }
        }
        Ok(())
    }

    fn new(
        options: StartThreadOptions,
        auth_manager: Arc<AuthManager>,
        agent_control: impl Into<AgentControlInit>,
    ) -> Self {
        Self {
            child_service_tier: None,
            ready_notification: ThreadReadyNotification::Emit,
            startup: None,
            options,
            auth_manager,
            inherited_runtime_auth: None,
            agent_control: agent_control.into(),
            parent_thread_id: None,
            parent_originator: None,
            prepared_child: None,
            forked_from_thread_id: None,
            fork_persistence: ForkPersistence::Copied,
            inherited_environments: None,
            fork_model_id_mapping: None,
            inherited_instructions: None,
            inherited_exec_policy: None,
            user_shell_override: None,
        }
    }
}

fn originator_from_service_name(service_name: Option<&str>) -> Option<String> {
    let service_name = service_name?.trim();
    for originator in [
        "codex_work_desktop",
        "codex_work_web",
        "codex_work_mobile",
        "codex_work_cca",
        "chatgpt_cca",
    ] {
        if service_name.eq_ignore_ascii_case(originator) {
            return Some(originator.to_string());
        }
    }
    None
}

fn effective_originator_value(
    metrics_service_name: Option<&str>,
    env_originator: Option<String>,
    persisted_originator: Option<String>,
    inherited_originator: Option<String>,
    default_originator: String,
) -> String {
    originator_from_service_name(metrics_service_name)
        .or(persisted_originator)
        .or(inherited_originator)
        .or(env_originator)
        .unwrap_or(default_originator)
}

/// The V1 owner checked against the supplied history. Reused runtimes and refreshed history
/// must belong to this session too.
pub(crate) struct RequiredResumeSessionId(pub SessionId);

pub(crate) struct ResumeThreadWithHistoryOptions {
    pub(crate) config: Config,
    pub(crate) request_country: codex_protocol::RequestCountry,
    pub(crate) prompt_cache_key: Option<PromptCacheKey>,
    pub(crate) initial_history: InitialHistory,
    pub(crate) agent_control: LocalAgentControl,
    pub(crate) session_source: SessionSource,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) environment_selections: Option<Vec<TurnEnvironmentSelection>>,
    pub(crate) inherited_environments: Option<TurnEnvironmentSnapshot>,
    pub(crate) inherited_instructions: Option<SessionInstructions>,
    pub(crate) inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
    pub(crate) client_mcp_extensions: Option<ClientMcpExtensions>,
    pub(crate) required_session_id: Option<SessionId>,
}

/// Shared, `Arc`-owned state for [`ThreadManager`]. This `Arc` is required to have a single
/// `Arc` reference that can be downgraded to by `LocalAgentControl` while preventing every single
/// function to require an `Arc<&Self>`.
pub(crate) struct ThreadManagerState {
    /// Keep approved changes in order through the optional write to the shared config.
    pub(crate) settings_update: Semaphore,
    // Eviction updates this registry and residency together, locking the registry first.
    pub(crate) threads: ThreadRegistry,
    guardian_policy_loader: Option<Arc<dyn GuardianPolicyLoader>>,
    shared_thread_instructions: shared_instructions::SharedThreadInstructionsProviders,
    thread_created_tx: broadcast::Sender<ThreadId>,
    thread_id_generator: ThreadIdGenerator,
    pub(crate) child_thread_id_generator: Option<ChildThreadIdGenerator>,
    agent_control_factory: Option<AgentControlFactory>,
    auth_manager: Arc<AuthManager>,
    runtime_auth: crate::runtime_auth::RuntimeAuthSlot,
    model_catalog: model_catalog::ThreadModelCatalog,
    git_root_discovery: Arc<GitRootDiscovery>,
    environment_manager: Arc<EnvironmentManager>,
    starting_mcp_runtimes: std::sync::Mutex<Vec<std::sync::Weak<StartupMcpInvalidations>>>,
    skills_service: Arc<HostSkillsService>,
    plugins_manager: Arc<PluginsManager>,
    mcp_manager: Arc<McpManager>,
    network_proxy_hosting: NetworkProxyHosting,
    code_mode_session_provider: Arc<dyn CodeModeSessionProvider>,
    pub(crate) extensions: Arc<ExtensionRegistry<Config>>,
    user_instructions_provider: Arc<dyn UserInstructionsProvider>,
    image_store: Arc<dyn AttachmentStore>,
    pub(crate) thread_store: Arc<dyn ThreadStore>,
    agent_graph_store: Option<Arc<dyn AgentGraphStore>>,
    attestation_provider: Option<Arc<dyn AttestationProvider>>,
    external_time_provider: Option<Arc<dyn TimeProvider>>,
    session_source: SessionSource,
    installation_id: String,
    analytics_events_client: Option<AnalyticsEventsClient>,
    // Captures submitted ops for testing purpose when test mode is enabled.
    ops_log: Option<SharedCapturedOps>,
}

pub use model_catalog::StartupModels;
pub use model_catalog::build_models_manager;
pub use model_catalog::build_startup_models;
pub use model_catalog::build_startup_models_with_runtime_auth;

/// Constructs the default image store that preserves inline images.
pub fn passthrough_image_store() -> Arc<dyn AttachmentStore> {
    Arc::new(InlineAttachmentStore)
}

/// Construct the default SQLite-backed agent graph store when local state is available.
pub fn local_agent_graph_store_from_state_db(
    state_db: Option<&StateDbHandle>,
) -> Option<Arc<dyn AgentGraphStore>> {
    state_db.map(|state_db| {
        Arc::new(LocalAgentGraphStore::new(Arc::clone(state_db))) as Arc<dyn AgentGraphStore>
    })
}

impl ThreadManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &Config,
        startup: StartupModels,
        codex_apps_tools_cache: CodexAppsToolsCache,
        session_source: SessionSource,
        environment_manager: Arc<EnvironmentManager>,
        extensions: Arc<ExtensionRegistry<Config>>,
        user_instructions_provider: Arc<dyn UserInstructionsProvider>,
        analytics_events_client: Option<AnalyticsEventsClient>,
        image_store: Arc<dyn AttachmentStore>,
        thread_store: Arc<dyn ThreadStore>,
        agent_graph_store: Option<Arc<dyn AgentGraphStore>>,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
        external_time_provider: Option<Arc<dyn TimeProvider>>,
    ) -> Self {
        let StartupModels {
            credentials: auth_manager,
            runtime_auth,
            installation_id,
            catalog: model_catalog,
        } = startup;
        let codex_home = config.codex_home.clone();
        let restriction_product = session_source.restriction_product();
        let (thread_created_tx, _) = broadcast::channel(THREAD_CREATED_CHANNEL_CAPACITY);
        let skills_service = Arc::new(HostSkillsService::new_with_restriction_product(
            codex_home.clone(),
            config.bundled_skills_enabled(),
            restriction_product,
        ));
        let plugins_manager = Arc::new(PluginsManager::new_with_options(
            codex_home.to_path_buf(),
            restriction_product,
            Arc::clone(&auth_manager),
            Arc::clone(&runtime_auth),
            skills_service.clone(),
        ));
        let mcp_manager = Arc::new(McpManager::new_with_extensions(
            Arc::clone(&plugins_manager),
            Arc::clone(&extensions),
            codex_apps_tools_cache,
        ));
        let code_mode_session_provider: Arc<dyn CodeModeSessionProvider> =
            if config.features.enabled(Feature::CodeModeHost)
                || config.code_mode.disable_in_process_fallback
            {
                Self::process_code_mode_session_provider(
                    config,
                    InstallContext::current().code_mode_host_program(),
                )
            } else {
                Arc::new(DisabledCodeModeSessionProvider)
            };
        Self {
            state: Arc::new(ThreadManagerState {
                settings_update: Semaphore::new(/*permits*/ 1),
                threads: ThreadRegistry::default(),
                guardian_policy_loader: None,
                shared_thread_instructions: Default::default(),
                thread_created_tx,
                thread_id_generator: default_thread_id_generator(),
                child_thread_id_generator: None,
                agent_control_factory: None,
                model_catalog,
                git_root_discovery: Arc::default(),
                environment_manager,
                starting_mcp_runtimes: std::sync::Mutex::new(Vec::new()),
                skills_service,
                plugins_manager,
                mcp_manager,
                network_proxy_hosting: NetworkProxyHosting::default(),
                code_mode_session_provider,
                extensions,
                user_instructions_provider,
                image_store,
                thread_store,
                agent_graph_store,
                attestation_provider,
                external_time_provider,
                auth_manager,
                runtime_auth,
                session_source,
                installation_id,
                analytics_events_client,
                ops_log: should_use_test_thread_manager_behavior()
                    .then(|| Arc::new(std::sync::Mutex::new(Vec::new()))),
            }),
            _test_codex_home_guard: None,
        }
    }

    /// Generate new thread IDs unless a local child has its own generator.
    pub fn with_thread_id_generator(
        mut self,
        generator: impl Fn() -> ThreadId + Send + Sync + 'static,
    ) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("thread ID generator must be set before thread manager is shared");
        };
        state.thread_id_generator = Arc::new(generator);
        self
    }

    /// Use the parent's ID to allocate a local child ID before saving the spawn edge.
    /// Install the generator before sharing the manager.
    /// Without a parent or this callback, Core uses the regular thread ID generator.
    pub fn with_child_thread_id_generator(
        mut self,
        generator: impl Fn(ThreadId) -> ThreadId + Send + Sync + 'static,
    ) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("child thread ID generator must be set before thread manager is shared");
        };
        state.child_thread_id_generator = Some(Box::new(generator));
        self
    }

    /// Selects the host-owned agent controller for every new or cold-resumed thread.
    ///
    /// The factory receives the thread's final ID and must return the controller for
    /// its agent tree. New roots use their thread ID as the controller identity;
    /// resumed threads must match their persisted session identity. Factory errors
    /// fail startup. Internal sessions inherit their parent's controller, and warm
    /// resume retains the live controller without calling the factory.
    ///
    /// Install this before starting threads. Without a factory, the manager uses
    /// the local backend. Host backends support MultiAgentV2; V1 requires local control.
    pub fn with_agent_control_factory<F, Fut>(mut self, factory: F) -> Self
    where
        F: Fn(ThreadId) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CodexResult<Arc<dyn AgentControl>>> + Send + 'static,
    {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("agent controller factory must be set before thread manager is shared");
        };
        state.agent_control_factory = Some(Arc::new(move |thread_id| Box::pin(factory(thread_id))));
        self
    }

    /// Set this before sharing the manager. Executor-only hosts cannot proxy local commands.
    pub fn with_network_proxy_hosting(mut self, hosting: NetworkProxyHosting) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("network proxy hosting must be set before the thread manager is shared");
        };
        state.network_proxy_hosting = hosting;
        self
    }

    /// Installs the host loader used to read Guardian policy for startup and refresh.
    pub fn with_guardian_policy_loader(mut self, loader: Arc<dyn GuardianPolicyLoader>) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("Guardian policy loader must be set before the thread manager is shared");
        };
        state.guardian_policy_loader = Some(loader);
        self
    }

    /// Attach launcher endpoints before sharing the manager. Isolated sessions use their own manager.
    pub fn with_parent_mcp_bindings(mut self, bindings: ParentMcpBindings) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("MCP bindings must be set before the thread manager is shared");
        };
        Arc::make_mut(&mut state.mcp_manager).parent_bindings = bindings;
        self
    }

    /// Samples host metrics without creating a Codex thread or code-mode session.
    /// Process-owned providers observe existing children; custom providers retain
    /// their transport's connection policy.
    pub async fn sample_code_mode_process_metrics(
        &self,
    ) -> Result<codex_code_mode::CodeModeProcessMetricsSample, String> {
        self.state
            .code_mode_session_provider
            .sample_process_metrics()
            .await
    }

    /// Replaces the process-wide provider before this manager is shared with threads.
    pub fn with_code_mode_session_provider(
        mut self,
        provider: Arc<dyn CodeModeSessionProvider>,
    ) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("code-mode session provider must be set before thread manager is shared");
        };
        state.code_mode_session_provider = provider;
        self
    }

    pub(crate) fn with_code_mode_host_program_for_tests(
        mut self,
        host_program: PathBuf,
        config: &Config,
    ) -> Self {
        let Some(state) = Arc::get_mut(&mut self.state) else {
            unreachable!("new thread manager state should not be shared");
        };
        state.code_mode_session_provider =
            Self::process_code_mode_session_provider(config, host_program);
        self
    }

    fn process_code_mode_session_provider(
        config: &Config,
        host_program: PathBuf,
    ) -> Arc<dyn CodeModeSessionProvider> {
        let provider = Arc::new(ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
            host_program,
        ));
        if config
            .features
            .enabled(Feature::CodeModeHostOutputTruncation)
        {
            Arc::new(LocalServerOutputProvider { inner: provider })
        } else {
            provider
        }
    }

    /// Construct with a dummy AuthManager containing the provided CodexAuth.
    /// Used for integration tests: should not be used by ordinary business logic.
    pub(crate) fn with_models_provider_for_tests(
        auth: CodexAuth,
        provider: ModelProviderInfo,
    ) -> Self {
        set_thread_manager_test_mode_for_tests(/*enabled*/ true);
        let codex_home = std::env::temp_dir().join(format!(
            "codex-thread-manager-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&codex_home)
            .unwrap_or_else(|err| panic!("temp codex home dir create failed: {err}"));
        let mut manager = Self::with_models_provider_and_home_for_tests(
            auth,
            provider,
            codex_home.clone(),
            Arc::new(EnvironmentManager::default_for_tests()),
        );
        manager._test_codex_home_guard = Some(TempCodexHomeGuard { path: codex_home });
        manager
    }

    /// Construct with a dummy AuthManager containing the provided CodexAuth and codex home.
    /// Used for integration tests: should not be used by ordinary business logic.
    pub(crate) fn with_models_provider_and_home_for_tests(
        auth: CodexAuth,
        provider: ModelProviderInfo,
        codex_home: PathBuf,
        environment_manager: Arc<EnvironmentManager>,
    ) -> Self {
        Self::with_models_provider_home_and_state_for_tests(
            auth,
            provider,
            codex_home,
            environment_manager,
            /*state_db*/ None,
        )
    }

    pub(crate) fn with_models_provider_home_and_state_for_tests(
        auth: CodexAuth,
        provider: ModelProviderInfo,
        codex_home: PathBuf,
        environment_manager: Arc<EnvironmentManager>,
        state_db: Option<StateDbHandle>,
    ) -> Self {
        set_thread_manager_test_mode_for_tests(/*enabled*/ true);
        let auth_manager = AuthManager::from_auth_for_testing(auth);
        let installation_id = uuid::Uuid::new_v4().to_string();
        let absolute_codex_home = match AbsolutePathBuf::from_absolute_path_checked(&codex_home) {
            Ok(codex_home) => codex_home,
            Err(err) => panic!("test codex_home should be absolute: {err}"),
        };
        let (thread_created_tx, _) = broadcast::channel(THREAD_CREATED_CHANNEL_CAPACITY);
        let restriction_product = SessionSource::Exec.restriction_product();
        let skills_service = Arc::new(HostSkillsService::new_with_restriction_product(
            absolute_codex_home.clone(),
            /*bundled_skills_enabled*/ true,
            restriction_product,
        ));
        let runtime_auth = crate::runtime_auth::RuntimeAuthSlot::default();
        let plugins_manager = Arc::new(PluginsManager::new_with_options(
            codex_home.clone(),
            restriction_product,
            Arc::clone(&auth_manager),
            Arc::clone(&runtime_auth),
            skills_service.clone(),
        ));
        let mcp_manager = Arc::new(McpManager::new(Arc::clone(&plugins_manager)));
        // This test constructor has no Config input. Tests that need a non-local
        // process store should construct ThreadManager::new with an explicit store.
        let thread_store: Arc<dyn ThreadStore> = Arc::new(LocalThreadStore::new(
            LocalThreadStoreConfig {
                codex_home: codex_home.clone(),
                sqlite: codex_state::SqliteConfig::new_for_testing(absolute_codex_home),
                default_model_provider_id: OPENAI_PROVIDER_ID.to_string(),
            },
            state_db.clone(),
        ));
        let agent_graph_store = local_agent_graph_store_from_state_db(state_db.as_ref());
        Self {
            state: Arc::new(ThreadManagerState {
                settings_update: Semaphore::new(/*permits*/ 1),
                runtime_auth,
                threads: ThreadRegistry::default(),
                guardian_policy_loader: None,
                shared_thread_instructions: Default::default(),
                thread_created_tx,
                thread_id_generator: default_thread_id_generator(),
                child_thread_id_generator: None,
                agent_control_factory: None,
                model_catalog: model_catalog::ThreadModelCatalog::new(
                    provider,
                    /*catalog*/ None,
                    Arc::new(codex_models_manager::manager::ModelCatalogSettings::disk(
                        codex_home,
                    )),
                    /*api_key_model_discovery_default*/ false,
                    codex_model_provider::ProviderAuthContext {
                        credentials: Arc::clone(&auth_manager),
                        runtime_auth: None,
                    },
                ),
                git_root_discovery: Arc::default(),
                environment_manager,
                starting_mcp_runtimes: std::sync::Mutex::new(Vec::new()),
                skills_service,
                plugins_manager,
                mcp_manager,
                network_proxy_hosting: NetworkProxyHosting::default(),
                code_mode_session_provider: Arc::new(DisabledCodeModeSessionProvider),
                extensions: empty_extension_registry(),
                user_instructions_provider: Arc::new(
                    crate::test_support::EmptyUserInstructionsProvider,
                ),
                image_store: passthrough_image_store(),
                thread_store,
                agent_graph_store,
                attestation_provider: None,
                external_time_provider: None,
                auth_manager,
                session_source: SessionSource::Exec,
                installation_id,
                analytics_events_client: None,
                ops_log: should_use_test_thread_manager_behavior()
                    .then(|| Arc::new(std::sync::Mutex::new(Vec::new()))),
            }),
            _test_codex_home_guard: None,
        }
    }

    pub fn session_source(&self) -> SessionSource {
        self.state.session_source.clone()
    }

    pub fn auth_manager(&self) -> Arc<AuthManager> {
        self.state.auth_manager.clone()
    }

    /// Return the harness owner initialized at startup, if runtime auth was enabled.
    pub fn runtime_auth_manager(&self) -> Option<Arc<RuntimeAuthManager>> {
        self.state.runtime_auth.get().cloned()
    }

    /// Share the harness runtime with an API client using this effective ChatGPT configuration.
    pub fn runtime_auth_for_config(
        &self,
        config: &Config,
    ) -> std::io::Result<Option<(Arc<RuntimeAuthManager>, codex_features::RuntimeAuthMode)>> {
        if config
            .features
            .enabled(codex_features::Feature::RuntimeAgentInstances)
        {
            codex_model_provider::validate_runtime_destination(Some(&config.chatgpt_base_url))
                .map_err(std::io::Error::other)?;
        }
        if !codex_runtime_agent_instance::is_openai_api_url(&config.chatgpt_base_url) {
            return Ok(None);
        }
        Ok(crate::runtime_auth::runtime_for_config(
            &self.state.runtime_auth,
            config,
            Arc::clone(&self.state.auth_manager),
            &self.state.installation_id,
        )
        .map(|runtime| (runtime, config.runtime_auth_mode)))
    }

    /// Initialize the selected thread owner's runtime, including after a feature enablement.
    pub fn runtime_auth_for_mcp_manager(
        &self,
        config: &Config,
        mcp_manager: &McpManager,
    ) -> std::io::Result<Option<(Arc<RuntimeAuthManager>, codex_features::RuntimeAuthMode)>> {
        Ok(crate::runtime_auth::runtime_for_config(
            &mcp_manager.plugins_manager().runtime_auth_slot(),
            config,
            mcp_manager.auth_manager(),
            &self.state.installation_id,
        )
        .map(|runtime| (runtime, config.runtime_auth_mode)))
    }

    pub fn skills_service(&self) -> Arc<HostSkillsService> {
        self.state.skills_service.clone()
    }

    pub fn plugins_manager(&self) -> Arc<PluginsManager> {
        self.state.plugins_manager.clone()
    }

    pub fn mcp_manager(&self) -> Arc<McpManager> {
        self.state.mcp_manager.clone()
    }

    pub fn environment_manager(&self) -> Arc<EnvironmentManager> {
        self.state.environment_manager.clone()
    }

    pub fn image_store(&self) -> Arc<dyn AttachmentStore> {
        Arc::clone(&self.state.image_store)
    }

    pub fn thread_store(&self) -> Arc<dyn ThreadStore> {
        Arc::clone(&self.state.thread_store)
    }

    /// Updates local realtime enrollment after a runtime feature decision changes.
    pub fn set_realtime_frames_local_enabled(&self, enabled: bool) {
        if let Some(store) = self
            .state
            .thread_store
            .as_any()
            .downcast_ref::<LocalThreadStore>()
        {
            store.set_realtime_frames_local_enabled(enabled);
        }
    }

    /// Starts the local rollout migration path after a runtime feature enablement.
    ///
    /// Startup config handles the initial launch in [`crate::ThreadStoreBuilder::build`]. This covers
    /// clients that decide to enable background migration after constructing the app-server.
    pub fn start_background_rollout_migration(&self) {
        let Some(store) = self
            .state
            .thread_store
            .as_any()
            .downcast_ref::<LocalThreadStore>()
        else {
            return;
        };
        let store = store.clone();
        tokio::spawn(async move {
            if let Err(err) = store.migrate_rollouts_on_startup().await {
                warn!("failed to migrate legacy rollouts on startup: {err}");
            }
        });
    }

    /// Refreshes every loaded thread and marks threads that are still being created.
    pub async fn invalidate_mcp_runtimes(&self) {
        self.invalidate_mcp_runtimes_for(McpRefreshReason::ExplicitInvalidation)
            .await;
    }

    pub async fn invalidate_mcp_runtimes_for(&self, reason: McpRefreshReason) {
        self.invalidate_starting_mcp_runtimes(reason);
        let threads = self
            .state
            .threads
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for thread in threads {
            thread.session.request_mcp_runtime_refresh(reason);
        }
    }

    /// Rebuilds loaded hook runtimes without reloading their session configurations.
    pub async fn refresh_hook_runtimes(&self) {
        let threads = self
            .state
            .threads
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for thread in threads {
            let config = thread.session.get_config().await;
            thread.session.refresh_hooks(config).await;
        }
    }

    fn invalidate_starting_mcp_runtimes(&self, reason: McpRefreshReason) {
        let mut starting = self
            .state
            .starting_mcp_runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        starting.retain(|runtime| {
            let Some(runtime) = runtime.upgrade() else {
                return false;
            };
            runtime
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(reason);
            true
        });
    }

    pub fn default_environment_requests(
        &self,
        cwd: &AbsolutePathBuf,
        workspace_roots: &[AbsolutePathBuf],
    ) -> Vec<TurnEnvironmentRequest> {
        default_thread_environment_requests(
            self.state.environment_manager.as_ref(),
            cwd,
            workspace_roots,
        )
    }

    pub(crate) fn git_root_discovery(&self) -> Arc<GitRootDiscovery> {
        Arc::clone(&self.state.git_root_discovery)
    }

    /// Finds the Git root using the shared, bounded background discovery service.
    pub async fn discover_git_root(&self, cwd: AbsolutePathBuf) -> Option<PathBuf> {
        self.state.git_root_discovery.discover(cwd).await
    }

    /// Returns the startup catalog. Use [`CodexThread::model_info`] for a live chat or
    /// [`Self::models_manager_for_config`] for a new destination.
    pub fn get_models_manager(&self) -> SharedModelsManager {
        self.state.model_catalog.manager.clone()
    }

    /// Select the app-server catalog using the same owner as thread requests.
    pub fn models_manager_for_config(&self, config: &Config) -> SharedModelsManager {
        self.state.model_catalog.for_config(
            &config.model_provider,
            config.model_catalog.as_ref(),
            config.features.enabled(Feature::ApiKeyModelDiscovery),
            self.catalog_auth_context(config),
            /*same_owner*/ true,
        )
    }

    /// Build a separate catalog with the harness's runtime identity and the caller's cache policy.
    pub fn temporary_models_manager_for_config(
        &self,
        config: &Config,
        factory: &dyn ModelCatalogFactory,
    ) -> SharedModelsManager {
        factory.build(
            self.catalog_auth_context(config)
                .model_provider(config.model_provider.clone()),
            config.model_catalog.clone(),
            config.features.enabled(Feature::ApiKeyModelDiscovery),
        )
    }

    fn catalog_auth_context(&self, config: &Config) -> ProviderAuthContext {
        self.state
            .thread_provider_auth(config, &self.state.auth_manager, &self.state.runtime_auth)
    }

    /// Resolves the model before starting or cold-resuming a thread with this manager's credentials.
    /// Pass the same options to [`Self::start_thread`]. For a live thread, use
    /// [`CodexThread::selected_model_info`].
    pub async fn resolve_startup_model(
        &self,
        options: &StartThreadOptions,
    ) -> CodexResult<Arc<ModelInfo>> {
        if options.internal_parent.is_some() {
            return Err(CodexErr::InvalidRequest(
                "startup model lookup does not support a captured internal parent".to_owned(),
            ));
        }
        let (source, _) = options.effective_sources(&self.state.session_source);
        let originator = self
            .state
            .effective_originator(
                &options.initial_history,
                options.metrics_service_name.as_deref(),
                &source,
                /*parent_thread_id*/ None,
                /*forked_from_thread_id*/ None,
                /*parent_originator*/ None,
            )
            .await;
        let manager = self
            .state
            .models_for_thread(
                &options.config,
                &self.catalog_auth_context(&options.config),
                &originator,
                &source,
            )
            .await;
        let (_, info) = Session::resolve_startup_model(
            manager.as_ref(),
            &options.config,
            &source,
            options.allow_provider_model_fallback,
        )
        .await?;
        Ok(info.model)
    }

    pub fn set_api_key_model_discovery_enabled(&self, enabled: bool) {
        self.state
            .model_catalog
            .set_api_key_model_discovery_enabled(enabled);
    }

    pub async fn list_models(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: codex_http_client::HttpClientFactory,
    ) -> Vec<ModelPreset> {
        self.state
            .model_catalog
            .manager
            .list_models(refresh_strategy, http_client_factory)
            .await
    }

    pub fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask> {
        self.state.model_catalog.manager.list_collaboration_modes()
    }

    pub async fn list_thread_ids(&self) -> Vec<ThreadId> {
        self.state.list_thread_ids().await
    }

    /// Reserves a Guardian policy revision before a host loads thread startup configuration.
    pub async fn reserve_guardian_policy_revision(&self) -> std::io::Result<u64> {
        self.state.threads.reserve_guardian_policy_revision().await
    }

    /// Loads managed Guardian requirements before publishing them to live and starting threads.
    /// A live thread can reject the update after the policy has been published.
    pub async fn refresh_guardian_policy(&self) -> std::io::Result<()> {
        let loader = self
            .state
            .guardian_policy_loader
            .as_deref()
            .ok_or_else(|| std::io::Error::other("Guardian policy loader is not configured"))?;
        self.state.threads.refresh_guardian_policy(loader).await
    }

    pub fn subscribe_thread_created(&self) -> broadcast::Receiver<ThreadId> {
        self.state.thread_created_tx.subscribe()
    }

    pub async fn get_thread(&self, thread_id: ThreadId) -> CodexResult<Arc<CodexThread>> {
        self.state.get_thread(thread_id).await
    }

    /// Checks the full registry without exposing any replacement runtime.
    pub async fn thread_registration(
        &self,
        thread_id: ThreadId,
        expected: &Arc<CodexThread>,
    ) -> ThreadRegistration {
        match self.state.threads.read().await.get(&thread_id) {
            Some(current) if Arc::ptr_eq(current, expected) => ThreadRegistration::Current,
            Some(_) => ThreadRegistration::Replaced,
            None => ThreadRegistration::Absent,
        }
    }

    /// Finds a registered runtime whose host-owned extension data matches the supplied scope.
    /// Unlike `get_thread`, this can return internal runtimes, but only after validating their
    /// explicit extension attachment. It never loads a missing runtime.
    pub async fn get_thread_with_extension<T: Send + Sync + 'static>(
        &self,
        thread_id: ThreadId,
        matches: impl FnOnce(&T) -> bool,
    ) -> CodexResult<Arc<CodexThread>> {
        let threads = self.state.threads.read().await;
        let thread = threads
            .get(&thread_id)
            .ok_or(CodexErr::ThreadNotFound(thread_id))?;
        let extension = thread.thread_extension_data().get::<T>();
        if extension.as_deref().is_some_and(matches) {
            Ok(Arc::clone(thread))
        } else {
            Err(CodexErr::ThreadNotFound(thread_id))
        }
    }

    /// Updates metadata for loaded and cold threads through one entrypoint.
    ///
    /// Loaded threads route through `CodexThread`/`LiveThread`, so metadata changes stay ordered
    /// with live rollout writes. Cold threads go directly to the store, which owns unloaded JSONL
    /// compatibility and SQLite metadata updates. This API always returns a materialized thread;
    /// if the store reports a successful no-op without one, it performs a fallback read.
    pub async fn update_thread_metadata(
        &self,
        thread_id: ThreadId,
        patch: ThreadMetadataPatch,
        include_archived: bool,
    ) -> CodexResult<StoredThread> {
        if let Ok(thread) = self.get_thread(thread_id).await {
            if thread.config_snapshot().await.ephemeral {
                return Err(CodexErr::InvalidRequest(format!(
                    "ephemeral thread does not support metadata updates: {thread_id}"
                )));
            }
            return thread
                .update_thread_metadata(patch, include_archived)
                .await
                .map_err(|err| thread_store_metadata_update_error(thread_id, err));
        }
        let updated = self
            .state
            .thread_store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch,
                include_archived,
            })
            .await
            .map_err(|err| match err {
                ThreadStoreError::ThreadNotFound { thread_id } => {
                    CodexErr::ThreadNotFound(thread_id)
                }
                err => thread_store_metadata_update_error(thread_id, err),
            })?;
        match updated {
            Some(thread) => Ok(thread),
            None => self
                .state
                .thread_store
                .read_thread(ReadThreadParams {
                    thread_id,
                    include_archived,
                    include_history: false,
                })
                .await
                .map_err(|err| thread_store_metadata_update_error(thread_id, err)),
        }
    }

    /// Moves a thread to, within, or out of a server-ordered section.
    pub async fn move_thread_to_section(
        &self,
        thread_id: ThreadId,
        section: Option<&str>,
        before_thread_id: Option<ThreadId>,
    ) -> CodexResult<()> {
        if let Ok(thread) = self.get_thread(thread_id).await {
            if thread.config_snapshot().await.ephemeral {
                return Err(CodexErr::InvalidRequest(format!(
                    "ephemeral thread does not support section moves: {thread_id}"
                )));
            }
            // Explicit placement must work before the first turn materializes the thread.
            thread.ensure_rollout_materialized().await;
            thread.flush_rollout().await?;
        }

        self.state
            .thread_store
            .move_thread_to_section(MoveThreadToSectionParams {
                thread_id,
                section: section.map(ToOwned::to_owned),
                before_thread_id,
            })
            .await
            .map_err(|err| thread_store_metadata_update_error(thread_id, err))
    }

    /// List `thread_id` plus all known descendants in its spawn subtree.
    pub async fn list_agent_subtree_thread_ids(
        &self,
        thread_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        let mut subtree_thread_ids = Vec::new();
        let mut seen_thread_ids = HashSet::new();
        subtree_thread_ids.push(thread_id);
        seen_thread_ids.insert(thread_id);

        if let Some(agent_graph_store) = self.state.agent_graph_store() {
            for descendant_id in agent_graph_store
                .list_thread_spawn_descendants(thread_id, /*status_filter*/ None)
                .await
                .map_err(|err| {
                    CodexErr::Fatal(format!("failed to load thread-spawn descendants: {err}"))
                })?
            {
                if seen_thread_ids.insert(descendant_id) {
                    subtree_thread_ids.push(descendant_id);
                }
            }
        }

        for descendant_id in self
            .agent_control()
            .runtime
            .list_live_agent_subtree_thread_ids(thread_id)
            .await?
        {
            if seen_thread_ids.insert(descendant_id) {
                subtree_thread_ids.push(descendant_id);
            }
        }

        Ok(subtree_thread_ids)
    }

    pub async fn start_thread(&self, options: StartThreadOptions) -> CodexResult<NewThread> {
        Box::pin(self.start_thread_inner(
            options, /*forked_from_thread_id*/ None, /*startup*/ None,
        ))
        .await
    }

    /// Starts a fresh internal session associated with an existing parent thread.
    pub async fn spawn_internal_session(
        &self,
        parent_thread_id: ThreadId,
        options: StartThreadOptions,
    ) -> CodexResult<NewThread> {
        self.spawn_internal_session_with_history(
            parent_thread_id,
            options,
            InitialHistory::New,
            /*inherited_instructions*/ None,
        )
        .await
    }

    /// Starts an internal session from an explicitly selected, committed history.
    ///
    /// The caller selects the history; this never reads an in-flight parent turn or
    /// appends an interruption marker. Authentication and budget still come from the parent.
    pub async fn fork_internal_session(
        &self,
        parent_thread_id: ThreadId,
        options: StartThreadOptions,
        history: Vec<RolloutItem>,
    ) -> CodexResult<NewThread> {
        self.spawn_internal_session_with_history(
            parent_thread_id,
            options,
            InitialHistory::Forked(history),
            /*inherited_instructions*/ None,
        )
        .await
    }

    pub(crate) async fn spawn_internal_session_with_history(
        &self,
        parent_thread_id: ThreadId,
        mut options: StartThreadOptions,
        history: InitialHistory,
        inherited_instructions: Option<SessionInstructions>,
    ) -> CodexResult<NewThread> {
        if !matches!(options.session_source, Some(SessionSource::Internal(_))) {
            return Err(CodexErr::InvalidRequest(
                "internal sessions require an internal session source".to_string(),
            ));
        }
        let parent = self.get_thread(parent_thread_id).await?;
        options.initial_history = history;
        options.internal_parent = Some(InternalSessionParent {
            thread_id: parent_thread_id,
            auth_manager: Arc::clone(&parent.session.services.auth_manager),
            agent_control: AgentControlInit::Provided {
                control: Arc::clone(&parent.session.services.agent_control),
                runtime: parent.session.services.local_agent_runtime.clone(),
            },
            originator: parent.config_snapshot().await.originator,
            inherited_instructions,
        });
        self.start_thread(options).await
    }

    /// Allocates a thread ID before startup so a caller can associate host-owned state with it.
    pub fn reserve_thread_id(&self) -> ThreadId {
        self.state.thread_id_generator.as_ref()()
    }

    async fn start_thread_inner(
        &self,
        mut options: StartThreadOptions,
        forked_from_thread_id: Option<ThreadId>,
        startup: Option<Arc<crate::session::startup::SessionStartup>>,
    ) -> CodexResult<NewThread> {
        let (session_source, thread_source) = options.effective_sources(&self.state.session_source);
        options.session_source = Some(session_source);
        options.thread_source = thread_source;
        let parent = options.internal_parent.take();
        if parent.is_some()
            && (!matches!(options.session_source, Some(SessionSource::Internal(_)))
                || matches!(options.initial_history, InitialHistory::Resumed(_)))
        {
            return Err(CodexErr::InvalidRequest(
                "a captured internal parent requires a new or forked internal session".to_owned(),
            ));
        }
        let mut request = if let Some(parent) = parent {
            let mut request =
                ThreadSpawnRequest::new(options, parent.auth_manager, parent.agent_control);
            request.parent_thread_id = Some(parent.thread_id);
            request.parent_originator = Some(parent.originator);
            request.inherited_instructions = parent.inherited_instructions;
            request.forked_from_thread_id = request.options.initial_history.forked_from_id();
            request
        } else {
            let agent_control = self.agent_control_for_config(&options.config);
            let mut request = ThreadSpawnRequest::new(
                options,
                Arc::clone(&self.state.auth_manager),
                agent_control,
            );
            request.forked_from_thread_id = forked_from_thread_id;
            request
        };
        request.startup = startup;
        self.state.spawn_thread(request).await
    }

    // TODO(jif) merge with fork_agent
    /// Spawn a subagent from a legacy thread's full persisted history.
    ///
    /// Paginated sources are rejected. For paginated thread forks, use
    /// [`ThreadStore::prepare_fork`] and [`Self::fork_prepared_thread`].
    pub async fn spawn_legacy_subagent(
        &self,
        forked_from_thread_id: ThreadId,
        mut options: StartThreadOptions,
    ) -> CodexResult<NewThread> {
        let fork_source = self.get_thread(forked_from_thread_id).await?;
        // Persist queued rollout updates before reading the fork snapshot.
        fork_source.ensure_rollout_materialized().await;
        fork_source.flush_rollout().await?;
        let stored_thread = fork_source
            .read_thread(
                /*include_archived*/ true, /*include_history*/ true,
            )
            .await
            .map_err(|err| {
                CodexErr::Fatal(format!(
                    "failed to read subagent fork source {forked_from_thread_id}: {err}"
                ))
            })?;
        let history = stored_thread_to_initial_history(stored_thread, fork_source.rollout_path())?;
        let inherited_multi_agent_version = fork_source
            .multi_agent_version()
            .unwrap_or(MultiAgentVersion::V1);
        options.initial_history = fork_history_from_snapshot(
            ForkSnapshot::Interrupted,
            history,
            InterruptedTurnHistoryMarker::from_config_and_version(
                &options.config,
                inherited_multi_agent_version,
            ),
        );
        self.start_thread_inner(options, Some(forked_from_thread_id), /*startup*/ None)
            .await
    }

    /// Resume a legacy thread by reading its full rollout history.
    ///
    /// Paginated sources are rejected. Load their context with
    /// [`ThreadStore::load_latest_model_context`] and pass it to
    /// [`Self::resume_thread_with_history`] instead.
    pub async fn resume_legacy_thread_from_rollout(
        &self,
        config: Config,
        rollout_path: PathBuf,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        client_mcp_extensions: ClientMcpExtensions,
    ) -> CodexResult<NewThread> {
        let initial_history = self
            .legacy_initial_history_from_rollout_path(rollout_path)
            .await?;
        Box::pin(self.resume_thread_with_history(
            config,
            initial_history,
            auth_manager,
            parent_trace,
            client_mcp_extensions,
        ))
        .await
    }

    /// Reloads a recorded Multi-Agent V2 child through its currently loaded immediate parent.
    ///
    /// The child keeps the existing parent-controlled reload semantics. Callers cannot supply
    /// configuration overrides, and an unavailable or unrecognized owner is an error.
    pub async fn ensure_multi_agent_v2_child_loaded(
        &self,
        child_thread_id: ThreadId,
    ) -> CodexResult<()> {
        let stored_thread = self
            .state
            .read_stored_thread(ReadThreadParams {
                thread_id: child_thread_id,
                include_archived: true,
                include_history: false,
            })
            .await?;
        let Some(parent_thread_id) = stored_thread.parent_thread_id else {
            return Err(CodexErr::InvalidRequest(format!(
                "thread {child_thread_id} is not a recorded multi-agent v2 child"
            )));
        };
        let parent = self.get_thread(parent_thread_id).await.map_err(|_| {
            CodexErr::InvalidRequest(format!(
                "cannot resume multi-agent v2 child {child_thread_id}: parent {parent_thread_id} is not loaded; resume the parent first"
            ))
        })?;
        parent
            .session
            .services
            .agent_control
            .ensure_child_loaded(parent_thread_id, child_thread_id)
            .await
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn resume_thread_with_history(
        &self,
        config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        client_mcp_extensions: ClientMcpExtensions,
    ) -> CodexResult<NewThread> {
        let agent_control = self.agent_control_for_config(&config);
        let (session_source, thread_source) = initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (self.state.session_source.clone(), None));
        let options = StartThreadOptions {
            initial_history,
            session_source: Some(session_source),
            thread_source,
            parent_trace,
            client_mcp_extensions,
            ..StartThreadOptions::new(config)
        };
        self.state
            .spawn_thread(ThreadSpawnRequest::new(
                options,
                auth_manager,
                agent_control,
            ))
            .await
    }

    pub(crate) async fn start_thread_with_user_shell_override_for_tests(
        &self,
        config: Config,
        user_shell_override: crate::shell::Shell,
        client_mcp_extensions: ClientMcpExtensions,
    ) -> CodexResult<NewThread> {
        let agent_control = self.agent_control_for_config(&config);
        let options = StartThreadOptions {
            client_mcp_extensions,
            ..StartThreadOptions::new(config)
        };
        let mut request =
            ThreadSpawnRequest::new(options, Arc::clone(&self.state.auth_manager), agent_control);
        request.user_shell_override = Some(user_shell_override);
        self.state.spawn_thread(request).await
    }

    pub(crate) async fn resume_legacy_thread_from_rollout_with_user_shell_override_for_tests(
        &self,
        config: Config,
        rollout_path: PathBuf,
        auth_manager: Arc<AuthManager>,
        user_shell_override: crate::shell::Shell,
        client_mcp_extensions: ClientMcpExtensions,
    ) -> CodexResult<NewThread> {
        let agent_control = self.agent_control_for_config(&config);
        let initial_history = self
            .legacy_initial_history_from_rollout_path(rollout_path)
            .await?;
        let (session_source, thread_source) = initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (self.state.session_source.clone(), None));
        let options = StartThreadOptions {
            initial_history,
            session_source: Some(session_source),
            thread_source,
            client_mcp_extensions,
            ..StartThreadOptions::new(config)
        };
        let mut request = ThreadSpawnRequest::new(options, auth_manager, agent_control);
        request.user_shell_override = Some(user_shell_override);
        self.state.spawn_thread(request).await
    }

    /// Removes the thread from the manager's internal map, though the thread is stored
    /// as `Arc<CodexThread>`, it is possible that other references to it exist elsewhere.
    /// Returns the thread if the thread was found and removed.
    pub async fn remove_thread(&self, thread_id: &ThreadId) -> Option<Arc<CodexThread>> {
        self.state.remove_thread(thread_id).await
    }

    /// Removes a runtime for a client request, leaving internal workers with their owner.
    /// The access check and removal share the same lock so a rejected worker stays registered.
    pub async fn remove_thread_for_client(
        &self,
        thread_id: &ThreadId,
    ) -> CodexResult<Option<Arc<CodexThread>>> {
        let mut threads = self.state.threads.write().await;
        if threads
            .get(thread_id)
            .is_some_and(|thread| thread.session_source.is_internal())
        {
            return Err(CodexErr::InvalidRequest(
                "live internal threads can only be removed by their owner".to_owned(),
            ));
        }
        Ok(ThreadRegistry::remove(&mut threads, thread_id))
    }

    /// Removes a thread only if `thread_id` still maps to `expected`.
    ///
    /// Delayed cleanup uses this to avoid removing a replacement runtime registered under the
    /// same thread ID.
    pub async fn remove_thread_if_matches(
        &self,
        thread_id: &ThreadId,
        expected: &Arc<CodexThread>,
    ) -> Option<Arc<CodexThread>> {
        self.state
            .remove_thread_if_matches(thread_id, expected)
            .await
    }

    /// Tries to shut down all tracked threads concurrently within the provided timeout.
    /// Threads that complete shutdown are removed from the manager; incomplete shutdowns
    /// remain tracked so callers can retry or inspect them later.
    pub async fn shutdown_all_threads_bounded(&self, timeout: Duration) -> ThreadShutdownReport {
        let threads = {
            let threads = self.state.threads.read().await;
            threads
                .iter()
                .map(|(thread_id, thread)| (*thread_id, Arc::clone(thread)))
                .collect::<Vec<_>>()
        };

        let mut shutdowns = threads
            .into_iter()
            .map(|(thread_id, thread)| async move {
                let outcome = match tokio::time::timeout(timeout, thread.shutdown_and_wait()).await
                {
                    Ok(Ok(())) => ShutdownOutcome::Complete,
                    Ok(Err(_)) => ShutdownOutcome::SubmitFailed,
                    Err(_) => ShutdownOutcome::TimedOut,
                };
                (thread_id, outcome)
            })
            .collect::<FuturesUnordered<_>>();
        let mut report = ThreadShutdownReport::default();

        while let Some((thread_id, outcome)) = shutdowns.next().await {
            match outcome {
                ShutdownOutcome::Complete => report.completed.push(thread_id),
                ShutdownOutcome::SubmitFailed => report.submit_failed.push(thread_id),
                ShutdownOutcome::TimedOut => report.timed_out.push(thread_id),
            }
        }

        let mut tracked_threads = self.state.threads.write().await;
        for thread_id in &report.completed {
            ThreadRegistry::remove(&mut tracked_threads, thread_id);
        }

        report
            .completed
            .sort_by_key(std::string::ToString::to_string);
        report
            .submit_failed
            .sort_by_key(std::string::ToString::to_string);
        report
            .timed_out
            .sort_by_key(std::string::ToString::to_string);
        report
    }

    /// Captures the parent's current settings for a persisted-history fork.
    /// Apply the returned settings to the new thread before starting its first turn.
    pub async fn fork_options_from_parent(
        &self,
        source_thread_id: ThreadId,
    ) -> CodexResult<(StartThreadOptions, CodexThreadSettingsOverrides)> {
        let parent = self.get_thread(source_thread_id).await?;
        let (config, settings, windows_sandbox_level, environments, reasoning_effort_pin) =
            parent.session.fork_config().await;
        let mut thread_extension_init = ExtensionDataInit::default();
        thread_extension_init.insert(reasoning_effort_pin);
        Ok((
            StartThreadOptions {
                request_country: settings.request_country,
                history_mode: Some(settings.history_mode),
                environments: Some(settings.environments.into_requests().environment_requests),
                inherited_environments: Some(environments),
                client_mcp_extensions: parent.client_mcp_extensions(),
                disabled_plugin_ids: Some(settings.disabled_plugin_ids),
                thread_extension_init,
                turn_extension_init: settings.turn_extension_init,
                ..StartThreadOptions::new(config)
            },
            CodexThreadSettingsOverrides {
                collaboration_mode: Some(settings.collaboration_mode),
                windows_sandbox_level: Some(windows_sandbox_level),
                ..Default::default()
            },
        ))
    }

    /// Fork a legacy thread by snapshotting its full rollout history according to
    /// `snapshot` and starting a new thread with identical configuration
    /// (unless overridden by the caller's options). The new thread has a fresh id.
    /// Fork history replaces `options.initial_history`; hosts can supply the new
    /// task's instruction provider through the same options as thread creation.
    ///
    /// Paginated sources are rejected. Use [`ThreadStore::prepare_fork`] and
    /// [`Self::fork_prepared_thread`] for paginated thread forks.
    pub async fn fork_legacy_thread<S>(
        &self,
        snapshot: S,
        options: StartThreadOptions,
        path: PathBuf,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        let snapshot = snapshot.into();
        let history = self.legacy_initial_history_from_rollout_path(path).await?;
        self.fork_thread_from_history(snapshot, options, history)
            .await
    }

    async fn legacy_initial_history_from_rollout_path(
        &self,
        rollout_path: PathBuf,
    ) -> CodexResult<InitialHistory> {
        let requested_rollout_path = rollout_path.clone();
        let stored_thread = self
            .state
            .thread_store
            .read_thread_by_rollout_path(ReadThreadByRolloutPathParams {
                rollout_path,
                include_archived: true,
                include_history: true,
            })
            .await
            .map_err(thread_store_rollout_read_error)?;
        stored_thread_to_initial_history(stored_thread, Some(requested_rollout_path))
    }

    /// Fork an existing thread from already-loaded store history.
    /// For an inherited session ID, use [`Self::fork_prepared_thread`] instead.
    pub async fn fork_thread_from_history<S>(
        &self,
        snapshot: S,
        options: StartThreadOptions,
        history: InitialHistory,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        self.fork_thread_with_initial_history(
            options,
            ForkHistory {
                snapshot: snapshot.into(),
                initial_history: history,
                persistence: ForkPersistence::Copied,
            },
        )
        .await
    }

    /// Fork prepared reference-backed history using the same snapshot semantics as copied forks.
    pub async fn fork_prepared_thread(
        &self,
        options: StartThreadOptions,
        prepared: PreparedFork,
        inherited_history_visibility: InheritedHistoryVisibility,
    ) -> CodexResult<NewThread> {
        let history = InitialHistory::Resumed(ResumedHistory {
            history_revision: None,
            conversation_id: prepared.source_thread_id,
            history: Arc::clone(&prepared.model_context),
            rollout_path: None,
        });
        let fork_persistence = ForkPersistence::Referenced {
            history_base: prepared.history_base,
            last_inherited_turn_id: prepared.last_inherited_turn_id.clone(),
            inherited_item_count: prepared.model_context.len(),
            inherited_history_visibility,
        };
        let result = self
            .fork_thread_with_initial_history(
                options,
                ForkHistory {
                    snapshot: ForkSnapshot::Interrupted,
                    initial_history: history,
                    persistence: fork_persistence,
                },
            )
            .await;
        drop(prepared);
        result
    }

    async fn fork_thread_with_initial_history(
        &self,
        mut options: StartThreadOptions,
        fork_history: ForkHistory,
    ) -> CodexResult<NewThread> {
        let ForkHistory {
            snapshot,
            initial_history: history,
            persistence: mut fork_persistence,
        } = fork_history;
        // `forked_from_id()` describes this history's existing lineage. When
        // forking a resumed thread, the child copies the resumed thread itself.
        let source_thread_id = match &history {
            InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
            InitialHistory::Forked(_) => history.forked_from_id(),
            InitialHistory::New | InitialHistory::Cleared => None,
        };
        // Capture the live source before later startup work can unload it. Keep
        // the fork's own providers, not the source's task-bound callback.
        let session_source = options
            .session_source
            .as_ref()
            .unwrap_or(&self.state.session_source);
        let source = self
            .state
            .source_for_spawn(session_source, source_thread_id)
            .await;
        // Keep the parent's request prefix while the side chat selects its own
        // effort through a configuration update, including on its first turn.
        if options.thread_source.as_ref().map(ThreadSource::as_str)
            == Some(ThreadSource::TUI_SIDE_CHAT)
            && let Some(parent) = &source
            && let Some(pin) = parent.session.active_reasoning_effort_pin().await
        {
            options.thread_extension_init.insert(pin);
        }
        let instructions = self
            .state
            .instructions_for_spawn(
                session_source,
                source.as_deref(),
                options.thread_instructions_provider.clone(),
            )
            .await;
        let fork_model_id_mapping =
            source.map(|thread| Arc::clone(&thread.session.services.model_id_mapping));
        let multi_agent_version = self
            .state
            .effective_multi_agent_version_for_spawn(
                &history,
                /*session_source*/ None,
                /*parent_thread_id*/ None,
                source_thread_id,
                &options.config,
            )
            .await;
        let inherits_session = options
            .thread_extension_init
            .get::<InheritedSessionId>()
            .is_some();
        // Like native agent forks, close the copied turn without telling the child it was interrupted.
        let interrupted_marker = if inherits_session && multi_agent_version.uses_v2_runtime() {
            InterruptedTurnHistoryMarker::Disabled
        } else {
            InterruptedTurnHistoryMarker::from_config_and_version(
                &options.config,
                multi_agent_version,
            )
        };
        options.initial_history = fork_history_from_snapshot(snapshot, history, interrupted_marker);
        if inherits_session
            && let ForkPersistence::Referenced {
                inherited_item_count,
                ..
            } = &mut fork_persistence
            && let InitialHistory::Forked(items) = &mut options.initial_history
        {
            if options.disabled_plugin_ids.is_none()
                && let Some(thread_id) = source_thread_id
            {
                options.disabled_plugin_ids =
                    codex_history::latest_disabled_plugin_ids(items, thread_id)
                        .map(<[String]>::to_vec);
            }
            *inherited_item_count = crate::agent::sanitize_agent_fork_prefix(
                items,
                *inherited_item_count,
                multi_agent_version,
            );
        }
        let agent_control = self.agent_control_for_config(&options.config);
        let mut request =
            ThreadSpawnRequest::new(options, Arc::clone(&self.state.auth_manager), agent_control);
        request.forked_from_thread_id = source_thread_id;
        request.fork_persistence = fork_persistence;
        request.inherited_instructions = Some(instructions);
        request.fork_model_id_mapping = fork_model_id_mapping;
        self.state.spawn_thread(request).await
    }

    pub(crate) fn agent_control(&self) -> LocalAgentControl {
        LocalAgentControl::new(
            Arc::downgrade(&self.state),
            self.state.thread_id_generator.clone(),
            /*rollout_budget*/ None,
        )
    }

    fn agent_control_for_config(&self, config: &Config) -> LocalAgentControl {
        LocalAgentControl::new(
            Arc::downgrade(&self.state),
            self.state.thread_id_generator.clone(),
            config.rollout_budget.clone(),
        )
    }

    #[cfg(test)]
    pub(crate) fn captured_ops(&self) -> Vec<(ThreadId, Op)> {
        self.state
            .ops_log
            .as_ref()
            .and_then(|ops_log| {
                ops_log.lock().ok().map(|log| {
                    log.iter()
                        .filter_map(|(thread_id, op)| {
                            capture_test_op(op).map(|op| (*thread_id, op))
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    }
}

impl ThreadManagerState {
    async fn models_for_thread(
        &self,
        config: &Config,
        provider_auth: &ProviderAuthContext,
        originator: &str,
        session_source: &SessionSource,
    ) -> SharedModelsManager {
        let manager = self.model_catalog.for_thread(
            &config.model_provider,
            config.model_catalog.as_ref(),
            config.features.enabled(Feature::ApiKeyModelDiscovery),
            provider_auth.clone(),
            Arc::ptr_eq(&provider_auth.credentials, &self.auth_manager),
            originator,
        );
        if session_source.is_non_root_agent() {
            // The final provider/auth/originator catalog may be new even when the base
            // manager was reused. Preserve loaded snapshots, including unsaved updates.
            manager
                .ensure_initialized(config.http_client_factory())
                .await;
        }
        manager
    }

    fn thread_provider_auth(
        &self,
        config: &Config,
        auth_manager: &Arc<AuthManager>,
        runtime_auth: &crate::runtime_auth::RuntimeAuthSlot,
    ) -> ProviderAuthContext {
        let runtime = crate::runtime_auth::runtime_for_config(
            runtime_auth,
            config,
            Arc::clone(auth_manager),
            &self.installation_id,
        );
        ProviderAuthContext {
            credentials: Arc::clone(auth_manager),
            runtime_auth: runtime.map(|runtime| (runtime, config.runtime_auth_mode)),
        }
    }

    pub(crate) fn shared_thread_instructions_provider(
        &self,
        root_thread_id: ThreadId,
        provider: Option<Arc<dyn ThreadInstructionsProvider>>,
    ) -> Option<Arc<dyn ThreadInstructionsProvider>> {
        self.shared_thread_instructions
            .for_root(root_thread_id, provider)
    }

    pub(crate) fn agent_graph_store(&self) -> Option<Arc<dyn AgentGraphStore>> {
        self.agent_graph_store.clone()
    }

    pub(crate) async fn list_thread_ids(&self) -> Vec<ThreadId> {
        self.threads
            .read()
            .await
            .iter()
            .filter_map(|(thread_id, thread)| {
                (!thread.session_source.is_internal()).then_some(*thread_id)
            })
            .collect()
    }

    /// List parent-child edges for currently loaded thread-spawn agents.
    pub(crate) async fn list_live_thread_spawn_edges(&self) -> Vec<(ThreadId, ThreadId)> {
        self.threads
            .read()
            .await
            .iter()
            .filter_map(|(thread_id, thread)| {
                if thread.session_source.is_internal() {
                    return None;
                }
                match &thread.session_source {
                    SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                        parent_thread_id,
                        ..
                    }) => Some((*parent_thread_id, *thread_id)),
                    _ => None,
                }
            })
            .collect()
    }

    /// Fetch a thread by ID or return ThreadNotFound.
    pub(crate) async fn get_thread(&self, thread_id: ThreadId) -> CodexResult<Arc<CodexThread>> {
        let threads = self.threads.read().await;
        match threads.get(&thread_id) {
            Some(thread) if !thread.session_source.is_internal() => Ok(thread.clone()),
            Some(_) | None => Err(CodexErr::ThreadNotFound(thread_id)),
        }
    }

    pub(crate) async fn read_stored_thread(
        &self,
        params: ReadThreadParams,
    ) -> CodexResult<StoredThread> {
        let thread_id = params.thread_id;
        self.thread_store
            .read_thread(params)
            .await
            .map_err(|err| match err {
                ThreadStoreError::ThreadNotFound { thread_id } => {
                    CodexErr::ThreadNotFound(thread_id)
                }
                ThreadStoreError::InvalidRequest { message } => {
                    if message.starts_with("no rollout found for thread id ") {
                        CodexErr::ThreadNotFound(thread_id)
                    } else {
                        CodexErr::Fatal(format!(
                            "failed to read stored thread {thread_id}: invalid thread-store request: {message}"
                        ))
                    }
                }
                err => CodexErr::Fatal(format!("failed to read stored thread {thread_id}: {err}")),
            })
    }

    pub(crate) async fn load_legacy_model_context(
        &self,
        params: LoadThreadHistoryParams,
    ) -> CodexResult<StoredModelContext> {
        let history = self
            .thread_store
            .load_history(params)
            .await
            .map_err(thread_store_rollout_read_error)?;
        Ok(StoredModelContext {
            thread_id: history.thread_id,
            revision: history.revision,
            items: history.items,
        })
    }

    pub(crate) async fn load_latest_model_context(
        &self,
        params: LoadThreadHistoryParams,
    ) -> CodexResult<StoredModelContext> {
        let thread_id = params.thread_id;
        self.thread_store
            .load_latest_model_context(params)
            .await
            .map_err(|err| match err {
                ThreadStoreError::ThreadNotFound { thread_id } => {
                    CodexErr::ThreadNotFound(thread_id)
                }
                err => CodexErr::Fatal(format!(
                    "failed to load model context for thread {thread_id}: {err}"
                )),
            })
    }

    pub(crate) async fn send_pinned_op(
        &self,
        thread: &CodexThread,
        op: Op,
        parent_turn_id: Option<String>,
        root_turn_id: Option<String>,
        residency_guard: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
        message_delivery: Option<crate::agent_communication::MessageDelivery>,
    ) -> CodexResult<String> {
        if let Some(ops_log) = &self.ops_log
            && let Ok(mut log) = ops_log.lock()
            && let Some(captured_op) = capture_test_op(&op)
        {
            log.push((thread.session.thread_id, captured_op));
        }
        thread
            .io
            .submit_with_trace(
                op,
                /*trace*/ None,
                parent_turn_id,
                root_turn_id,
                residency_guard,
                message_delivery,
            )
            .await
    }

    pub(crate) async fn remove_thread_if_matches(
        &self,
        thread_id: &ThreadId,
        expected: &Arc<CodexThread>,
    ) -> Option<Arc<CodexThread>> {
        let mut threads = self.threads.write().await;
        if threads
            .get(thread_id)
            .is_some_and(|thread| Arc::ptr_eq(thread, expected))
        {
            ThreadRegistry::remove(&mut threads, thread_id)
        } else {
            None
        }
    }

    /// Remove a thread from the manager by ID, returning it when present.
    pub(crate) async fn remove_thread(&self, thread_id: &ThreadId) -> Option<Arc<CodexThread>> {
        let mut threads = self.threads.write().await;
        ThreadRegistry::remove(&mut threads, thread_id)
    }

    pub(crate) async fn effective_multi_agent_version_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: Option<&SessionSource>,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        config: &Config,
    ) -> MultiAgentVersion {
        let inherited = self
            .initial_multi_agent_version_for_spawn(
                initial_history,
                session_source,
                parent_thread_id,
                forked_from_thread_id,
            )
            .await;
        config.multi_agent_version_for_model(inherited)
    }

    async fn initial_multi_agent_version_for_spawn(
        &self,
        initial_history: &InitialHistory,
        session_source: Option<&SessionSource>,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> Option<MultiAgentVersion> {
        let inherited_thread_id = match session_source {
            Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            })) => Some(*parent_thread_id),
            _ => match initial_history {
                InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
                InitialHistory::Forked(_) => forked_from_thread_id.or(parent_thread_id),
                InitialHistory::New | InitialHistory::Cleared => parent_thread_id,
            },
        };
        let inherited_multi_agent_version = match inherited_thread_id {
            Some(thread_id) => self
                .get_thread(thread_id)
                .await
                .ok()
                .and_then(|thread| thread.multi_agent_version()),
            None => None,
        };
        resolve_multi_agent_version(initial_history, inherited_multi_agent_version)
    }

    async fn source_for_spawn(
        &self,
        session_source: &SessionSource,
        source_id: Option<ThreadId>,
    ) -> Option<Arc<CodexThread>> {
        self.get_thread(session_source.parent_thread_id().or(source_id)?)
            .await
            .ok()
    }

    /// Selects instruction sources for a newly spawned runtime without loading providers.
    ///
    /// Fresh roots, cold resumes, and root forks retain the global and any supplied
    /// thread provider. The session's AgentsMdManager loads them at startup and
    /// subsequent context captures. Subagents inherit applied parent snapshots and
    /// any thread provider that explicitly opts into sharing with descendants.
    /// A root fork without a provider preserves the live source's thread snapshot,
    /// never its task-bound provider. Hosts must supply a provider for offline forks.
    /// Warm resumes retain the existing session and do not call this function.
    async fn instructions_for_spawn(
        &self,
        session_source: &SessionSource,
        source: Option<&CodexThread>,
        thread_provider: Option<Arc<dyn ThreadInstructionsProvider>>,
    ) -> SessionInstructions {
        let inherited = match source {
            Some(source) => source.session.inherited_instructions().await,
            None => SessionInstructions::default(),
        };
        if session_source.is_non_root_agent() {
            inherited
        } else {
            SessionInstructions {
                user_provider: Some(Arc::clone(&self.user_instructions_provider)),
                thread_provider,
                thread: inherited.thread,
                ..Default::default()
            }
        }
    }

    async fn inherited_originator_for_parent_thread(
        &self,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
    ) -> Option<String> {
        let inherited_thread_id = match session_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            }) => Some(*parent_thread_id),
            _ => parent_thread_id.or(forked_from_thread_id),
        };
        let thread = self.get_thread(inherited_thread_id?).await.ok()?;
        let originator = thread.config_snapshot().await.originator;
        (!originator.is_empty()).then_some(originator)
    }

    async fn effective_originator(
        &self,
        initial_history: &InitialHistory,
        metrics_service_name: Option<&str>,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        parent_originator: Option<String>,
    ) -> String {
        let persisted_originator = initial_history.get_session_originator();
        let inherited_originator = match initial_history {
            InitialHistory::New | InitialHistory::Cleared => {
                self.inherited_originator_for_parent_thread(
                    session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await
            }
            InitialHistory::Forked(_) if persisted_originator.is_none() => {
                self.inherited_originator_for_parent_thread(
                    session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await
            }
            InitialHistory::Resumed(_) | InitialHistory::Forked(_) => None,
        };

        let env_originator = std::env::var(CODEX_INTERNAL_ORIGINATOR_OVERRIDE_ENV_VAR)
            .is_ok()
            .then(|| originator().value);
        effective_originator_value(
            metrics_service_name,
            env_originator,
            persisted_originator,
            inherited_originator.or(parent_originator),
            originator().value,
        )
    }

    /// Start a newly spawned agent. Both history modes use the same options captured
    /// from the spawning turn; only history ownership and persistence differ.
    pub(crate) async fn spawn_child_thread(
        &self,
        mut options: StartThreadOptions,
        agent_control: LocalAgentControl,
        parent_thread_id: Option<ThreadId>,
        inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
        spawn_service_tier: Option<String>,
    ) -> CodexResult<NewThread> {
        (options.client_mcp_extensions, options.prompt_cache_key) =
            self.inherited_child_settings(parent_thread_id).await;
        let forked = matches!(options.initial_history, InitialHistory::Forked(_));
        let (auth_manager, runtime_auth) = self.inherited_child_auth(parent_thread_id).await;
        let mut request = ThreadSpawnRequest::new(options, auth_manager, agent_control);
        request.inherited_runtime_auth = Some(runtime_auth);
        request.parent_thread_id = parent_thread_id;
        request.inherited_exec_policy = inherited_exec_policy;
        request.child_service_tier = spawn_service_tier.map(ChildServiceTier::Requested);
        if forked {
            request.forked_from_thread_id = parent_thread_id;
            request.fork_persistence = ForkPersistence::CopiedDeferred;
        }
        self.spawn_thread(request).await
    }

    /// Starts a host-reserved child using inheritance captured from this manager's parent.
    pub(crate) async fn spawn_host_child_thread(
        &self,
        options: StartThreadOptions,
        agent_control: AgentControlInit,
        parent_thread_id: ThreadId,
        inheritance: crate::agent::host::PreparedChildInheritance,
    ) -> CodexResult<NewThread> {
        options.reserved_thread_id.ok_or_else(|| {
            CodexErr::InvalidRequest("prepared child startup requires a reserved thread ID".into())
        })?;
        let (auth_manager, runtime_auth) = self.inherited_child_auth(Some(parent_thread_id)).await;
        let mut request = ThreadSpawnRequest::new(options, auth_manager, agent_control);
        request.inherited_runtime_auth = Some(runtime_auth);
        request.ready_notification = ThreadReadyNotification::Defer;
        request.parent_thread_id = Some(parent_thread_id);
        let history_initialization = match &request.options.initial_history {
            InitialHistory::Forked(_) => {
                request.forked_from_thread_id = Some(parent_thread_id);
                request.fork_persistence = ForkPersistence::CopiedDeferred;
                HistoryInitialization::WarmFork
            }
            InitialHistory::New => HistoryInitialization::New,
            InitialHistory::Resumed(_) | InitialHistory::Cleared => {
                return Err(CodexErr::InvalidRequest(
                    "prepared spawn requires new or forked history".into(),
                ));
            }
        };
        request.inherited_instructions = Some(inheritance.instructions);
        request.inherited_exec_policy = inheritance.exec_policy;
        request.child_service_tier = inheritance
            .spawn_service_tier
            .map(ChildServiceTier::Requested);
        request.prepared_child = Some(PreparedChildOrigin {
            history_initialization,
            originator: inheritance.originator,
            attachment_source: inheritance.attachment_source,
        });
        self.spawn_thread(request).await
    }

    pub(crate) async fn resume_thread_with_history_with_source(
        &self,
        options: ResumeThreadWithHistoryOptions,
    ) -> CodexResult<NewThread> {
        let ResumeThreadWithHistoryOptions {
            config,
            request_country,
            prompt_cache_key,
            initial_history,
            agent_control,
            session_source,
            parent_thread_id,
            environment_selections,
            inherited_environments,
            inherited_instructions,
            inherited_exec_policy,
            client_mcp_extensions,
            required_session_id,
        } = options;
        let (parent_client_mcp_extensions, inherited_prompt_cache_key) =
            self.inherited_child_settings(parent_thread_id).await;
        let client_mcp_extensions = client_mcp_extensions.unwrap_or(parent_client_mcp_extensions);
        let prompt_cache_key = prompt_cache_key.unwrap_or(inherited_prompt_cache_key);
        let thread_source = initial_history.get_resumed_thread_source();
        let mut options = StartThreadOptions {
            request_country,
            prompt_cache_key,
            initial_history,
            session_source: Some(session_source),
            thread_source,
            environments: environment_selections.map(|selections| {
                selections
                    .into_iter()
                    .map(TurnEnvironmentSelection::into_request)
                    .collect()
            }),
            client_mcp_extensions,
            ..StartThreadOptions::new(config)
        };
        if let Some(session_id) = required_session_id {
            options
                .thread_extension_init
                .insert(RequiredResumeSessionId(session_id));
        }
        let mut request =
            ThreadSpawnRequest::new(options, Arc::clone(&self.auth_manager), agent_control);
        request.parent_thread_id = parent_thread_id;
        request.child_service_tier = Some(ChildServiceTier::Reload);
        request.inherited_environments = inherited_environments;
        request.inherited_instructions = inherited_instructions;
        request.inherited_exec_policy = inherited_exec_policy;
        self.spawn_thread(request).await
    }

    async fn inherited_child_auth(
        &self,
        parent_thread_id: Option<ThreadId>,
    ) -> (Arc<AuthManager>, crate::runtime_auth::RuntimeAuthSlot) {
        let threads = self.threads.read().await;
        match parent_thread_id.and_then(|id| threads.get(&id)) {
            Some(parent) => (
                Arc::clone(&parent.session.services.auth_manager),
                Arc::clone(&parent.session.services.runtime_auth),
            ),
            None => (
                Arc::clone(&self.auth_manager),
                Arc::clone(&self.runtime_auth),
            ),
        }
    }

    async fn inherited_child_settings(
        &self,
        parent_thread_id: Option<ThreadId>,
    ) -> (ClientMcpExtensions, PromptCacheKey) {
        let Some(parent_thread_id) = parent_thread_id else {
            return Default::default();
        };
        self.get_thread(parent_thread_id)
            .await
            .map(|parent| {
                (
                    parent.session.services.client_mcp_extensions.clone(),
                    parent
                        .session
                        .services
                        .model_client
                        .prompt_cache_key_policy(),
                )
            })
            .unwrap_or_default()
    }

    /// Spawn a new thread with optional history and register it with the manager.
    fn spawn_thread(&self, request: ThreadSpawnRequest) -> BoxFuture<'_, CodexResult<NewThread>> {
        // Erase the startup future here so each caller doesn't compile its own copy.
        Box::pin(self.spawn_thread_inner(request))
    }

    async fn spawn_thread_inner(&self, mut request: ThreadSpawnRequest) -> CodexResult<NewThread> {
        let cancellation = request
            .options
            .config
            .config_layer_stack
            .mcp_ema_cancellation()
            .for_startup();
        request.options.config.config_layer_stack = request
            .options
            .config
            .config_layer_stack
            .with_mcp_ema_cancellation(cancellation);
        let runtime = request.agent_control.runtime().clone();
        let options = &request.options;
        let source = options
            .session_source
            .as_ref()
            .unwrap_or(&self.session_source);
        request.parent_thread_id = request
            .parent_thread_id
            .or_else(|| options.initial_history.get_resumed_parent_thread_id())
            .or_else(|| source.parent_thread_id());
        request.apply_startup_policies()?;
        let membership = runtime.admit_session(request.parent_thread_id)?;
        let owns_startup = request.startup.is_none();
        let startup_state = Arc::clone(
            request
                .startup
                .get_or_insert_with(|| Arc::new(SessionStartup::default())),
        );
        startup_state.hold_membership(membership);
        let startup_guard =
            owns_startup.then(|| SessionStartupGuard::new(Arc::clone(&startup_state)));
        let ThreadSpawnRequest {
            child_service_tier,
            ready_notification,
            startup,
            options,
            auth_manager,
            inherited_runtime_auth,
            agent_control,
            parent_thread_id,
            parent_originator,
            prepared_child,
            forked_from_thread_id,
            fork_persistence,
            inherited_environments,
            fork_model_id_mapping,
            inherited_instructions,
            inherited_exec_policy,
            user_shell_override,
        } = request;
        let history_initialization = if let Some(child) = &prepared_child {
            child.history_initialization
        } else if matches!(
            &options.initial_history,
            InitialHistory::New | InitialHistory::Forked(_)
        ) && let Some(source_thread_id) = forked_from_thread_id
        {
            if let Ok(source) = self.get_thread(source_thread_id).await
                && source.agent_status().await != AgentStatus::Shutdown
            {
                HistoryInitialization::WarmFork
            } else {
                HistoryInitialization::ColdFork
            }
        } else {
            HistoryInitialization::from_history(&options.initial_history)
        };
        let StartThreadOptions {
            inherited_multi_agent_version,
            mut config,
            prevent_daybreak_program_propagation_enrollment,
            request_country,
            prompt_cache_key,
            thread_instructions_provider,
            allow_provider_model_fallback,
            initial_history,
            create_preparation,
            resume_preparation,
            internal_parent: _,
            history_mode,
            session_source,
            thread_source,
            attached_thread,
            dynamic_tools,
            metrics_service_name,
            parent_trace,
            environments: environment_requests,
            inherited_environments: captured_environments,
            user_instructions: supplied_user_instructions,
            mut thread_extension_init,
            turn_extension_init,
            client_mcp_extensions,
            mut reserved_thread_id,
            disabled_plugin_ids,
        } = options;
        if prevent_daybreak_program_propagation_enrollment {
            thread_extension_init.insert(crate::agent::helper_daybreak::PreventRootEnrollment);
        }
        if resume_preparation.is_some()
            && (config.ephemeral || !matches!(&initial_history, InitialHistory::Resumed(_)))
        {
            return Err(CodexErr::InvalidRequest(
                "thread store resume preparation requires a persisted resumed thread".to_string(),
            ));
        }
        if create_preparation.is_some()
            && (config.ephemeral
                || !matches!(
                    &initial_history,
                    InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_)
                ))
        {
            return Err(CodexErr::InvalidRequest(
                "thread store create preparation requires a persisted new thread".to_string(),
            ));
        }
        let mut inherited_environments = captured_environments.or(inherited_environments);
        if let Some(ids) = initial_history.resumed_spawn_environment_ids() {
            let mut limit = ids.to_vec();
            if let Some(parent_ids) = &config.spawn_environment_ids {
                limit.retain(|id| parent_ids.contains(id));
            }
            // On resume, limit the parent's environments to those granted to the child.
            if let Some(snapshot) = &mut inherited_environments {
                snapshot
                    .environments
                    .retain(|env| limit.contains(&env.selection().environment_id));
            }
            config.spawn_environment_ids = Some(limit);
        }
        let session_source = session_source.unwrap_or_else(|| self.session_source.clone());
        if let Some(parent_id) = parent_thread_id
            && thread_extension_init
                .get::<crate::UsageAttributionPolicy>()
                .is_none()
            && let Some(parent) = self.threads.read().await.get(&parent_id)
            && let Some(policy) = parent
                .thread_extension_data()
                .get::<crate::UsageAttributionPolicy>()
        {
            thread_extension_init.insert(*policy);
        }
        if thread_extension_init.get::<InheritedSessionId>().is_some()
            && (session_source.is_non_root_agent()
                || !matches!(
                    (&initial_history, &fork_persistence),
                    (InitialHistory::New, _)
                        | (
                            InitialHistory::Forked(_),
                            ForkPersistence::Referenced { .. }
                        )
                ))
        {
            return Err(CodexErr::InvalidRequest(
                "an inherited agent session ID requires a new thread or a prepared fork started directly by the host"
                    .to_string(),
            ));
        }
        // Older callers and saved reviewers identify isolation through their source.
        // New internal callers supply an explicit runtime policy before startup.
        let isolation = thread_extension_init
            .get::<SessionIsolation>()
            .map(|policy| *policy)
            .unwrap_or_else(|| {
                if crate::guardian::is_basic_session_source(&session_source) {
                    SessionIsolation::Isolated
                } else {
                    SessionIsolation::Inherit
                }
            });
        thread_extension_init.insert(isolation);
        let environment_requests = environment_requests
            .or_else(|| {
                let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) = &session_source
                else {
                    return None;
                };
                inherited_environments
                    .as_ref()
                    .map(TurnEnvironmentSnapshot::inheritable_requests)
            })
            .unwrap_or_else(|| {
                default_thread_environment_requests(
                    self.environment_manager.as_ref(),
                    &config.cwd,
                    &config.workspace_roots,
                )
            });
        let is_resumed_thread = matches!(&initial_history, InitialHistory::Resumed(_));
        if reserved_thread_id.is_some() && matches!(&initial_history, InitialHistory::Resumed(_)) {
            return Err(CodexErr::InvalidRequest(
                "reserved thread ID cannot be used when resuming a thread".to_string(),
            ));
        }
        if let InitialHistory::Resumed(resumed) = &initial_history {
            let mut threads = self.threads.write().await;
            if let Some(thread) = threads.get(&resumed.conversation_id).cloned() {
                if thread_extension_init
                    .get::<RequiredResumeSessionId>()
                    .is_some_and(|required| {
                        thread.session_source.is_internal()
                            || required.0 != thread.session.session_id()
                    })
                {
                    return Err(CodexErr::ThreadNotFound(resumed.conversation_id));
                }
                if thread.is_running() {
                    // The parent's pool still owns this runtime and its rollout writer.
                    // Returning it would report success without allowing client access.
                    if matches!(
                        thread.session_source,
                        SessionSource::Internal(InternalSessionSource::Guardian)
                    ) {
                        return Err(CodexErr::InvalidRequest(
                            "cannot resume a live Guardian reviewer; use thread/read to inspect it, or resume after its parent is unloaded".to_owned(),
                        ));
                    }
                    if let Some(requested_rollout_path) = resumed.rollout_path.as_deref()
                        && thread.rollout_path().as_deref() != Some(requested_rollout_path)
                    {
                        return Err(CodexErr::InvalidRequest(format!(
                            "thread {} is already running with a different rollout path",
                            resumed.conversation_id
                        )));
                    }
                    let session_configured =
                        thread.startup_metadata().to_session_configured_event();
                    startup_state.release_membership();
                    if let Some(startup_guard) = startup_guard {
                        startup_guard.disarm();
                    }
                    return Ok(NewThread {
                        thread_id: resumed.conversation_id,
                        session_configured,
                        thread,
                    });
                }
                ThreadRegistry::remove(&mut threads, &resumed.conversation_id);
            }
        }
        if !session_source.is_internal()
            && let Err(error) = runtime
                .shutdown
                .run_until_cancelled(self.threads.prepare_startup_guardian_policy(
                    &mut config,
                    self.guardian_policy_loader.as_deref(),
                ))
                .await
                .ok_or(CodexErr::TurnAborted)?
        {
            warn!(kind = ?error.kind(), "could not load Guardian policy for startup");
            return Err(CodexErr::InvalidRequest(
                "Could not load Guardian policy for thread startup".into(),
            ));
        }
        let supplied_thread_instructions =
            thread_extension_init.remove::<InheritedThreadInstructions>();
        let supplied_exec_policy = thread_extension_init.remove::<InheritedExecPolicy>();
        if isolation != SessionIsolation::Inherit
            && (supplied_exec_policy.is_some() || supplied_thread_instructions.is_some())
        {
            return Err(CodexErr::InvalidRequest(
                "isolated sessions cannot install host-inherited startup settings".to_string(),
            ));
        }
        let inherited_exec_policy = match (inherited_exec_policy, supplied_exec_policy) {
            (Some(_), Some(_)) => {
                return Err(CodexErr::InvalidRequest(
                    "cannot combine a local and a transported execution policy".to_string(),
                ));
            }
            (None, Some(snapshot)) => Some(Arc::new(
                ExecPolicyManager::from_inherited(&snapshot, &config.config_layer_stack).await?,
            )),
            (local, None) => local,
        };
        let agent_control = match (&self.agent_control_factory, agent_control) {
            (Some(factory), AgentControlInit::Local(local)) => {
                let thread_id = match &initial_history {
                    InitialHistory::Resumed(resumed) => resumed.conversation_id,
                    InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
                        *reserved_thread_id
                            .get_or_insert_with(|| local.runtime.generate_thread_id())
                    }
                };
                AgentControlInit::Provided {
                    control: factory(thread_id).await?,
                    runtime: local.runtime,
                }
            }
            (_, control) => control,
        };
        // Both resume entry points must restore identities before children can be loaded lazily.
        if let InitialHistory::Resumed(resumed) = &initial_history
            && initial_history
                .get_multi_agent_version()
                .is_some_and(MultiAgentVersion::uses_v2_runtime)
            && !session_source.is_non_root_agent()
            && let AgentControlInit::Local(control) = &agent_control
        {
            control
                .restore_v2_agent_metadata(&config, resumed.conversation_id)
                .await;
        }
        let mut instructions = match inherited_instructions {
            Some(instructions) => instructions,
            None if isolation != SessionIsolation::Inherit => SessionInstructions::default(),
            None => {
                let source = self
                    .source_for_spawn(&session_source, parent_thread_id.or(forked_from_thread_id))
                    .await;
                self.instructions_for_spawn(
                    &session_source,
                    source.as_deref(),
                    thread_instructions_provider,
                )
                .await
            }
        };
        if let Some(fixed) = supplied_thread_instructions {
            instructions.thread_provider = Some(fixed);
        }
        if let Some(supplied) = supplied_user_instructions {
            instructions.user = supplied.instructions;
            instructions.user_provider = None;
            config.startup_warnings.extend(supplied.warnings);
        }
        let (exec_policy, multi_agent_version) = match isolation {
            SessionIsolation::Isolated | SessionIsolation::Explicit => {
                (None, Some(MultiAgentVersion::Disabled))
            }
            SessionIsolation::Inherit if inherited_multi_agent_version.is_some() => {
                (inherited_exec_policy, inherited_multi_agent_version)
            }
            SessionIsolation::Inherit => (
                inherited_exec_policy,
                self.initial_multi_agent_version_for_spawn(
                    &initial_history,
                    Some(&session_source),
                    parent_thread_id,
                    forked_from_thread_id,
                )
                .await,
            ),
        };
        let (originator, attachment_source) = match prepared_child {
            Some(child) => (child.originator, child.attachment_source),
            None => (
                self.effective_originator(
                    &initial_history,
                    metrics_service_name.as_deref(),
                    &session_source,
                    parent_thread_id,
                    forked_from_thread_id,
                    parent_originator,
                )
                .await,
                forked_from_thread_id
                    .filter(|_| matches!(&initial_history, InitialHistory::Forked(_))),
            ),
        };
        let startup_context = ThreadStartupContext {
            history_initialization,
            instructions,
            exec_policy,
            multi_agent_version,
            parent_rollout_thread_trace: agent_control
                .runtime()
                .parent_rollout_thread_trace(&session_source)
                .await,
            originator,
            attachment_source,
        };
        let (extensions, mcp_manager) = if isolation != SessionIsolation::Inherit {
            let extensions = thread_extension_init
                .get::<codex_extension_api::IsolatedSessionExtensions<Config>>()
                .map(|extensions| Arc::clone(&extensions.0))
                .unwrap_or_else(empty_extension_registry);
            let mcp_manager = McpManager::new_with_extensions(
                Arc::clone(&self.plugins_manager),
                Arc::clone(&extensions),
                CodexAppsToolsCache::default(),
            );
            (extensions, Arc::new(mcp_manager))
        } else {
            (Arc::clone(&self.extensions), Arc::clone(&self.mcp_manager))
        };
        let tracked_session_source = session_source.clone();
        let startup_invalidations = Arc::new(StartupMcpInvalidations::default());
        {
            let mut starting = self
                .starting_mcp_runtimes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            starting.retain(|runtime| runtime.strong_count() != 0);
            starting.push(Arc::downgrade(&startup_invalidations));
        }
        let windows_sandbox_proxy_settings_mode = if matches!(
            &session_source,
            SessionSource::Internal(InternalSessionSource::Guardian)
        ) {
            codex_sandboxing::WindowsSandboxProxySettingsMode::Preserve
        } else {
            codex_sandboxing::WindowsSandboxProxySettingsMode::Reconcile
        };
        // A resumed actor and its descendants share an owner, not the harness default's credentials.
        let (runtime_auth, plugins_manager, analytics_events_client) = if Arc::ptr_eq(
            &auth_manager,
            &self.auth_manager,
        ) {
            (
                inherited_runtime_auth.unwrap_or_else(|| Arc::clone(&self.runtime_auth)),
                Arc::clone(&self.plugins_manager),
                self.analytics_events_client.clone(),
            )
        } else {
            let threads = self.threads.read().await;
            if let Some(parent) = parent_thread_id
                .or(forked_from_thread_id)
                .and_then(|id| threads.get(&id))
                .filter(|parent| Arc::ptr_eq(&parent.session.services.auth_manager, &auth_manager))
            {
                (
                    inherited_runtime_auth
                        .unwrap_or_else(|| Arc::clone(&parent.session.services.runtime_auth)),
                    Arc::clone(&parent.session.services.plugins_manager),
                    Some(parent.session.services.analytics_events_client.clone()),
                )
            } else {
                let runtime_auth = inherited_runtime_auth.unwrap_or_default();
                let plugins = Arc::new(
                    self.plugins_manager
                        .for_auth_context(Arc::clone(&auth_manager), Arc::clone(&runtime_auth)),
                );
                let runtime_provider = config
                    .features
                    .enabled(Feature::RuntimeAgentInstances)
                    .then(|| (Arc::clone(&runtime_auth), config.runtime_auth_mode));
                let analytics = self.analytics_events_client.as_ref().map(|client| {
                        let api_key_headers = if codex_model_provider::provider_uses_first_party_auth_path(
                            &config.model_provider,
                        ) {
                            match config.model_provider.build_header_map() {
                                Ok(headers) => headers,
                                Err(error) => {
                                    tracing::warn!(%error, "failed to resolve analytics resource selectors");
                                    return codex_analytics::AnalyticsEventsClient::disabled();
                                }
                            }
                        } else {
                            Default::default()
                        };
                        client.for_auth_context(
                            Arc::clone(&auth_manager),
                            config.chatgpt_base_url.clone(),
                            runtime_provider,
                            api_key_headers,
                        )
                    });
                if let Some(client) = &analytics {
                    plugins.set_analytics_events_client(client.clone());
                }
                (runtime_auth, plugins, analytics)
            }
        };
        let mcp_manager = if Arc::ptr_eq(&plugins_manager, &self.plugins_manager) {
            mcp_manager
        } else {
            Arc::new(mcp_manager.for_plugins_manager(Arc::clone(&plugins_manager)))
        };
        let inherited_guardian =
            thread_extension_init.get::<crate::guardian::GuardianReviewerInference>();
        if inherited_guardian.is_some()
            && !matches!(
                &session_source,
                SessionSource::Internal(InternalSessionSource::Guardian)
            )
        {
            return Err(CodexErr::InvalidRequest(
                "a shared Guardian catalog requires an internal Guardian reviewer".to_string(),
            ));
        }
        let models_manager = tokio::select! {
            biased;
            _ = agent_control.runtime().shutdown.cancelled() => {
                if let Some(startup_guard) = startup_guard {
                    startup_guard.cleanup().await;
                }
                return Err(CodexErr::TurnAborted);
            }
            manager = async {
                let provider_auth = self.thread_provider_auth(&config, &auth_manager, &runtime_auth);
                if let Some(guardian_provider) = &config.guardian_model_provider {
                    let provider = provider_auth.model_provider(guardian_provider.info.clone());
                    // A trusted provider catalog must not read snapshots from the Actor's cache.
                    let mut settings = codex_models_manager::manager::ModelCatalogSettings::default();
                    settings.skip_bundled_seed = guardian_provider.info.model_catalog_url.is_some();
                    settings.api_key_model_discovery_default = config
                        .config_layer_stack
                        .requirements_toml()
                        .feature_requirements
                        .as_ref()
                        .and_then(|requirements| requirements.entries.get(Feature::ApiKeyModelDiscovery.key()))
                        .copied()
                        .unwrap_or(true);
                    let guardian_catalog = provider.models_manager_with_settings(
                        /*config_model_catalog*/ None,
                        settings,
                    );
                    let guardian_catalog = guardian_catalog
                        .for_originator(&startup_context.originator)
                        .unwrap_or(guardian_catalog);
                    thread_extension_init.insert(crate::guardian::GuardianInferenceContext::resolve(
                        &config,
                        guardian_provider,
                        provider_auth.clone(),
                        provider,
                        guardian_catalog,
                    ));
                }
                if let Some(inference) = inherited_guardian {
                    Arc::clone(&inference.0.models_manager)
                } else {
                    self.models_for_thread(
                        &config,
                        &provider_auth,
                        &startup_context.originator,
                        &session_source,
                    )
                    .await
                }
            } => manager,
        };
        let registered = Arc::new(AtomicBool::new(false));
        thread_extension_init.insert(ThreadRegistrationReceipt(Arc::clone(&registered)));
        let spawn_result = Session::spawn(SessionSpawnArgs {
            child_service_tier,
            attached_thread,
            startup,
            config,
            request_country,
            prompt_cache_key,
            allow_provider_model_fallback,
            instructions: startup_context.instructions,
            installation_id: self.installation_id.clone(),
            auth_manager,
            runtime_auth,
            models_manager,
            git_root_discovery: Arc::clone(&self.git_root_discovery),
            environment_manager: Arc::clone(&self.environment_manager),
            skills_service: Arc::clone(&self.skills_service),
            plugins_manager,
            mcp_manager,
            network_proxy_hosting: self.network_proxy_hosting,
            code_mode_session_provider: Arc::clone(&self.code_mode_session_provider),
            extensions,
            conversation_history: initial_history,
            create_preparation,
            resume_preparation,
            history_initialization: startup_context.history_initialization,
            disabled_plugin_ids,
            requested_history_mode: history_mode,
            fork_persistence,
            // Keep only the manager registration internal. The session and its saved
            // history retain Guardian's existing identity for metadata, filtering and resume.
            session_source: match session_source {
                SessionSource::Internal(InternalSessionSource::Guardian) => {
                    SessionSource::SubAgent(SubAgentSource::Other(
                        crate::guardian::GUARDIAN_REVIEWER_NAME.to_owned(),
                    ))
                }
                source => source,
            },
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator: startup_context.originator,
            agent_control,
            dynamic_tools,
            metrics_service_name,
            inherited_environments,
            inherited_model_id_mapping: fork_model_id_mapping,
            inherited_exec_policy: startup_context.exec_policy,
            parent_rollout_thread_trace: startup_context.parent_rollout_thread_trace,
            user_shell_override,
            parent_trace,
            environment_requests,
            thread_extension_init,
            turn_extension_init,
            client_mcp_extensions,
            reserved_thread_id,
            analytics_events_client,
            image_store: Arc::clone(&self.image_store),
            thread_store: Arc::clone(&self.thread_store),
            attestation_provider: self.attestation_provider.clone(),
            external_time_provider: self.external_time_provider.clone(),
            inherited_multi_agent_version: startup_context.multi_agent_version,
            git_enrichment_policy: if matches!(
                &tracked_session_source,
                SessionSource::Internal(
                    InternalSessionSource::Guardian | InternalSessionSource::MemoryConsolidation
                )
            ) {
                GitEnrichmentPolicy::Skip
            } else {
                GitEnrichmentPolicy::Fresh
            },
            windows_sandbox_proxy_settings_mode,
        })
        .await;
        let (session, io) = match spawn_result {
            Ok(spawned) => spawned,
            Err(error) => {
                if let Some(startup_guard) = startup_guard {
                    startup_guard.cleanup().await;
                }
                return Err(error);
            }
        };
        if let Some(source_thread_id) = startup_context.attachment_source
            && session.live_thread().is_some()
            && self.thread_store.supports_thread_attachments()
        {
            // Fork initialization already handles persistence. Copy current membership before
            // registration, but do not fail the conversation fork for attachment metadata errors.
            let thread_id = session.thread_id();
            if let Err(error) = self
                .thread_store
                .copy_thread_attachments(source_thread_id, thread_id)
                .await
            {
                warn!(%thread_id, %source_thread_id, %error, "failed to copy fork attachments");
            }
        }
        let finalize_result = tokio::select! {
            biased;
            _ = runtime.shutdown.cancelled() => Err(CodexErr::TurnAborted),
            result = self.finalize_thread_spawn(session, io, tracked_session_source, &registered) => result,
        };
        let (new_thread, tier_acceptance) = match finalize_result {
            Ok(registered) => registered,
            Err(error) => {
                if let Some(startup_guard) = startup_guard {
                    startup_guard.cleanup().await;
                }
                return Err(error);
            }
        };
        if matches!(ready_notification, ThreadReadyNotification::Emit) {
            new_thread.thread.emit_thread_ready_lifecycle().await;
        }
        for reason in std::mem::take(
            &mut *startup_invalidations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ) {
            new_thread
                .thread
                .session
                .request_mcp_runtime_refresh(reason);
        }
        if is_resumed_thread {
            new_thread.thread.emit_thread_resume_lifecycle().await;
        }
        startup_state.release_membership();
        if let Some(startup_guard) = startup_guard {
            startup_guard.disarm();
        }
        // Cancelling this wait must leave the registered runtime and the host handoff intact.
        if let Some(accepted) = tier_acceptance {
            let _ = accepted.await;
        }
        Ok(new_thread)
    }

    async fn finalize_thread_spawn(
        &self,
        session: Arc<Session>,
        io: SessionIo,
        session_source: SessionSource,
        registered: &AtomicBool,
    ) -> CodexResult<(NewThread, Option<ServiceTierAcceptance>)> {
        let thread_id = session.thread_id();
        let event = io.next_event().await?;
        let mut session_configured = match event {
            Event {
                id,
                msg: EventMsg::SessionConfigured(session_configured),
            } if id == INITIAL_SUBMIT_ID => session_configured,
            _ => {
                return Err(CodexErr::SessionConfiguredNotFirstEvent);
            }
        };

        let mut startup_config = session.get_config().await;
        let mcp_ema_cancellation = startup_config
            .config_layer_stack
            .mcp_ema_cancellation()
            .clone();
        let policy_changed = "Guardian policy changed during startup; retry starting the thread";
        let check_guardian = !session_source.is_internal();
        let mut reload_policy = false;
        let mut pending_refresh: Option<watch::Receiver<()>> = None;
        let startup_error = loop {
            if let Some(mut pending) = pending_refresh.take() {
                let _ = pending.changed().await;
            }
            if std::mem::take(&mut reload_policy) {
                // A revision orders load starts. Re-read here because the startup may
                // have read newer local requirements than the published snapshot did.
                let Ok(snapshot) = self
                    .threads
                    .load_startup_guardian_policy(self.guardian_policy_loader.as_deref())
                    .await
                else {
                    break policy_changed.to_owned();
                };
                if session.refresh_guardian_policy(&snapshot).await
                    != crate::ConfigRefreshOutcome::Published
                {
                    break policy_changed.to_owned();
                }
                startup_config = session.get_config().await;
                session_configured.approvals_reviewer = startup_config.approvals_reviewer;
            }
            let pending_service_tier = if self.agent_control_factory.is_some()
                || matches!(
                    &session.agent_runtime,
                    crate::agent::host::AgentRuntimeServices::Host(services)
                        if services.service_tier.is_some()
                ) {
                session.lock_pending_service_tier().await
            } else {
                None
            };
            let mut registry = self.threads.state.write().await;
            if check_guardian && let Some(wait) = registry.pending_guardian_refresh() {
                pending_refresh = Some(wait);
                continue;
            }
            let revision = startup_config.guardian_policy_revision;
            let refresh_crossed_load = registry.published_guardian_revision > revision;
            if let std::collections::hash_map::Entry::Vacant(entry) =
                registry.threads.entry(thread_id)
            {
                if check_guardian && refresh_crossed_load {
                    reload_policy = true;
                    continue;
                }
                // Source validity is held through insertion, after the last await.
                let binding = (check_guardian && revision != 0)
                    .then(|| startup_config.config_layer_stack.guardian_policy_binding())
                    .flatten()
                    .map(codex_config::CloudConfigBundleBinding::read);
                if binding.as_ref().is_some_and(|binding| {
                    binding.status != codex_config::CloudConfigBundleBindingStatus::Current
                }) {
                    break policy_changed.to_owned();
                }
                mcp_ema_cancellation.publish();
                // Reload revokes pending snapshots before listing registered threads.
                if session.isolation == SessionIsolation::Explicit
                    && mcp_ema_cancellation.is_cancelled()
                {
                    break "Session policy changed during startup; retry starting the thread"
                        .to_owned();
                }
                let thread = Arc::new(CodexThread::new(
                    Arc::clone(&session),
                    io,
                    ThreadStartupMetadata::from(&session_configured),
                    session_configured.rollout_path.clone(),
                    session_source,
                ));
                // All registration checks passed; publish the receipt with this insertion.
                registered.store(true, Ordering::Release);
                entry.insert(Arc::clone(&thread));
                let tier_acceptance = pending_service_tier.and_then(|(mut state, update)| {
                    state.service_tier_acceptance =
                        crate::agent::host::propagate_config_update(&session, update);
                    state.shared_service_tier_pending = false;
                    state.service_tier_acceptance.clone()
                });
                let new_thread = NewThread {
                    thread_id,
                    thread,
                    session_configured,
                };
                return Ok((new_thread, tier_acceptance));
            }
            break format!("thread {thread_id} is already running");
        };

        if let Err(err) = io.shutdown_and_wait().await {
            warn!(%thread_id, %err, %startup_error, "failed to shut down rejected thread");
        }
        Err(CodexErr::InvalidRequest(startup_error))
    }

    pub(crate) fn notify_thread_created(&self, thread_id: ThreadId) {
        let _ = self.thread_created_tx.send(thread_id);
    }
}

fn stored_thread_to_initial_history(
    stored_thread: StoredThread,
    rollout_path: Option<PathBuf>,
) -> CodexResult<InitialHistory> {
    let thread_id = stored_thread.thread_id;
    let history = stored_thread.history.ok_or_else(|| {
        CodexErr::Fatal(format!(
            "thread {thread_id} did not include persisted history"
        ))
    })?;
    Ok(InitialHistory::Resumed(ResumedHistory {
        history_revision: history.revision,
        conversation_id: thread_id,
        history: Arc::new(history.items),
        rollout_path: rollout_path.or(stored_thread.rollout_path),
    }))
}

fn thread_store_rollout_read_error(err: ThreadStoreError) -> CodexErr {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => CodexErr::ThreadNotFound(thread_id),
        ThreadStoreError::InvalidRequest { message } => CodexErr::InvalidRequest(message),
        err => CodexErr::Fatal(format!("failed to read thread by rollout path: {err}")),
    }
}

fn thread_store_metadata_update_error(thread_id: ThreadId, err: ThreadStoreError) -> CodexErr {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => CodexErr::ThreadNotFound(thread_id),
        ThreadStoreError::InvalidRequest { message } => CodexErr::InvalidRequest(message),
        ThreadStoreError::Unsupported { operation } => CodexErr::UnsupportedOperation(format!(
            "thread metadata update is not supported by this store: {operation}"
        )),
        err => CodexErr::Fatal(format!(
            "failed to update thread metadata {thread_id}: {err}"
        )),
    }
}

fn fork_history_from_snapshot(
    snapshot: ForkSnapshot,
    history: InitialHistory,
    interrupted_marker: InterruptedTurnHistoryMarker,
) -> InitialHistory {
    // Finish replay on the borrowed source before cloning any shared rollout records.
    let source = history.get_rollout_items();
    match snapshot {
        ForkSnapshot::TruncateBeforeNthUserMessage(n) => {
            let len = truncation::fork_prefix_len(source, n);
            if len == 0 {
                return InitialHistory::New;
            }
            let mut items = into_fork_items(history);
            items.truncate(len);
            InitialHistory::Forked(items)
        }
        ForkSnapshot::Interrupted => {
            if matches!(history, InitialHistory::New | InitialHistory::Cleared) {
                return history;
            }
            let turn = truncation::unfinished_turn(source);
            let mut items = into_fork_items(history);
            if let Some(turn) = turn {
                turn.close(&mut items, interrupted_marker);
            }
            InitialHistory::Forked(items)
        }
    }
}

fn into_fork_items(history: InitialHistory) -> Vec<RolloutItem> {
    match history {
        InitialHistory::New | InitialHistory::Cleared => Vec::new(),
        InitialHistory::Resumed(resumed) => Arc::unwrap_or_clone(resumed.history),
        InitialHistory::Forked(items) => items,
    }
}

#[cfg(test)]
#[path = "thread_manager_tests.rs"]
mod tests;
