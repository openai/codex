use crate::WithTurnExtensionData;
use crate::agent::AgentStatus;
use crate::agent::api::AgentControl;
use crate::config::ConstraintResult;
use crate::context::ContextualUserFragment;
use crate::context::GuardianReviewEvidence;
use crate::elicitation::ElicitationRegistration;
use crate::session::SessionIo;
use crate::session::SessionSettingsUpdate;
use crate::session::Submission;
use crate::session::emit_subagent_session_started;
use crate::session::inject::plaintext_agent_messages;
use crate::session::new_submission_id;
use crate::session::session::AppServerClientMetadata;
use crate::session::session::Session;
use crate::session::startup_prewarm::PrewarmEligibility;
use crate::session::startup_prewarm::PrewarmInput;
use crate::session::step_settings::StepSettingsUpdate;
use crate::thread_startup_metadata::ThreadStartupMetadata;
use chrono::DateTime;
use chrono::Utc;
use codex_diagnostics::Gauge;
use codex_diagnostics::GaugeGuard;
use codex_exec_server::SelectedCapabilityRootsStatus;
use codex_extension_api::ConversationHistorySnapshot;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::SessionIsolation;
use codex_extension_api::ThreadIdleCause;
use codex_features::Feature;
use codex_history::HistoryInitialization;
use codex_history::RolloutItem;
use codex_models_manager::ModelsManagerConfig;
use codex_otel::SessionTelemetry;
use codex_otel::current_span_w3c_trace_context;
use codex_protocol::RequestCountry;
use codex_protocol::ThreadId;
use codex_protocol::ToolName;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ProfileWorkspaceRoot;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::turn_input::InjectedResponseItem;
use codex_protocol::turn_input::ItemRetention;
use codex_protocol::turn_input::RecoverTurnRequest;
use codex_protocol::turn_input::StartIfIdleSubmission;
use codex_protocol::turn_input::SteerSubmission;
use codex_protocol::turn_input::SuspendTurnOutcome;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::turn_input::TurnInputMode;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;
use codex_protocol::user_input::UserInput;
use codex_thread_store::PersistContext;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadMetadataPatch;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreResult;
use codex_user_input::ResolvedUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use rmcp::model::ReadResourceRequestParams;
use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use codex_rollout::state_db::StateDbHandle;

static LIVE_THREADS: Gauge = Gauge::new("core.threads.live");

/// The live settings needed to display a thread list or search result.
#[derive(Debug, PartialEq)]
pub struct ThreadViewSettings {
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub environments: Vec<ThreadEnvironmentView>,
    pub session_source: SessionSource,
}

/// The selected workspace for display, without the environment's execution config.
#[derive(Debug, PartialEq)]
pub struct ThreadEnvironmentView {
    pub environment_id: String,
    pub cwd: PathUri,
    pub workspace_roots: Vec<PathUri>,
}

impl From<&TurnEnvironmentSelection> for ThreadEnvironmentView {
    fn from(selection: &TurnEnvironmentSelection) -> Self {
        Self {
            environment_id: selection.environment_id.clone(),
            cwd: selection.cwd.clone(),
            workspace_roots: selection.workspace_roots.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ThreadConfigSnapshot {
    /// Trusted host country inherited by future turns.
    pub request_country: RequestCountry,
    /// Host data inherited by future turns; not included in persisted settings.
    pub turn_extension_init: codex_extension_api::ExtensionDataInit,
    pub model: String,
    pub model_provider_id: String,
    pub service_tier: Option<String>,
    pub approval_policy: AskForApproval,
    pub approvals_reviewer: ApprovalsReviewer,
    pub permission_profile: PermissionProfile,
    /// Resolved Full Access across the thread and every selected environment.
    pub full_access: bool,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub environments: TurnEnvironmentSelections,
    pub workspace_roots: Vec<AbsolutePathBuf>,
    pub profile_workspace_roots: Vec<ProfileWorkspaceRoot>,
    pub ephemeral: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_summary: Option<ReasoningSummary>,
    pub personality: Option<Personality>,
    pub collaboration_mode: CollaborationMode,
    pub session_source: SessionSource,
    pub history_mode: ThreadHistoryMode,
    pub forked_from_thread_id: Option<ThreadId>,
    pub parent_thread_id: Option<ThreadId>,
    pub thread_source: Option<ThreadSource>,
    pub originator: String,
    pub disabled_plugin_ids: Vec<String>,
}

impl ThreadConfigSnapshot {
    pub fn cwd(&self) -> &AbsolutePathBuf {
        &self.environments.legacy_fallback_cwd
    }

    pub fn environment_selections(&self) -> &[TurnEnvironmentSelection] {
        &self.environments.environments
    }

    /// Whether every selected environment has resolved configuration.
    pub fn are_environments_configured(&self) -> bool {
        self.environment_selections().iter().all(|selection| {
            matches!(
                selection.config,
                EnvironmentConfigState::FromThread | EnvironmentConfigState::Ready(_)
            )
        })
    }

    pub fn sandbox_policy(&self) -> SandboxPolicy {
        if let [environment] = self.environment_selections()
            && environment.environment_id != codex_exec_server::LOCAL_ENVIRONMENT_ID
        {
            return codex_protocol::permissions::remote_compatibility_sandbox_policy(
                &self.permission_profile,
                self.cwd().as_path(),
            );
        }
        codex_sandboxing::compatibility_sandbox_policy_for_permission_profile(
            &self.permission_profile,
            self.cwd().as_path(),
        )
    }
}

/// Thread settings overrides that app-server validates before starting a turn.
#[derive(Clone, Default)]
pub struct CodexThreadSettingsOverrides {
    /// Omission preserves the runtime country.
    pub request_country: Option<RequestCountry>,
    /// Replaces the data captured by future turns. Omission preserves it.
    pub turn_extension_init: Option<codex_extension_api::ExtensionDataInit>,
    pub environments: Option<TurnEnvironmentRequests>,
    pub runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    pub profile_workspace_roots: Option<Vec<ProfileWorkspaceRoot>>,
    pub approval_policy: Option<AskForApproval>,
    pub approvals_reviewer: Option<ApprovalsReviewer>,
    /// Retained selection when restoring an effective reviewer forced by policy.
    pub requested_approvals_reviewer: Option<ApprovalsReviewer>,
    pub sandbox_policy: Option<SandboxPolicy>,
    pub permission_profile: Option<PermissionProfile>,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub windows_sandbox_level: Option<WindowsSandboxLevel>,
    pub model: Option<String>,
    pub effort: Option<Option<ReasoningEffort>>,
    pub summary: Option<ReasoningSummary>,
    pub service_tier: Option<Option<String>>,
    pub collaboration_mode: Option<CollaborationMode>,
    pub personality: Option<Personality>,
    pub disabled_plugin_ids: Option<Vec<String>>,
}

/// Controls how cloud catalog refresh shares time with catalog lock contention.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloudCatalogRefreshPolicy {
    /// The caller sets any deadline for the entire refresh.
    Standard,
    /// Keep the original budget after early input admission, but while idle
    /// allow a full lookup budget once the catalog lock is acquired.
    ExtendWhileIdle { budget: std::time::Duration },
}

/// Result of publishing a loaded configuration snapshot for a thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum ConfigRefreshOutcome {
    /// The resolved configuration was published.
    Published,
    /// The captured owner changed; the caller must reload before retrying.
    Stale,
    /// Resolution failed. The scope may still have published a fail-closed configuration.
    Rejected,
}

pub use codex_guardian_context::GuardianRootMessage;

pub use codex_guardian_reviewer::GuardianAuthorizationVersion;
pub use codex_guardian_reviewer::GuardianRootSnapshot;

/// An atomic snapshot of admission for the thread's current turn slot.
///
/// A slot may be reserved before Core assigns it a turn ID. This snapshot does
/// not include work draining after an abort removes the slot.
#[derive(Clone, Debug, Eq, PartialEq)]
#[must_use]
pub enum TurnAdmissionState {
    /// Core does not own a current turn slot.
    Idle,
    /// The slot is reserved, but execution has not been admitted.
    Pending { turn_id: Option<String> },
    /// Execution was admitted; the slot remains admitted through finishing.
    Admitted { turn_id: String },
}

pub struct CodexThread {
    pub(crate) session: Arc<Session>,
    pub(crate) io: SessionIo,
    // Queued agent mail owns a read guard until handled or dropped; eviction needs a write guard.
    pub(crate) residency_gate: Arc<RwLock<()>>,
    // Registration source controls live access and lifecycle hooks. Managed Guardian
    // reviewers keep their existing subagent identity inside the session.
    pub(crate) session_source: SessionSource,
    startup_metadata: ThreadStartupMetadata,
    rollout_path: Option<PathBuf>,
    out_of_band_elicitations: Mutex<OutOfBandElicitations>,
    _diagnostics_guard: GaugeGuard,
}

#[derive(Default)]
struct OutOfBandElicitations {
    count: i64,
    registration: Option<ElicitationRegistration>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct BackgroundTerminalInfo {
    pub item_id: String,
    pub process_id: String,
    pub command: String,
    pub cwd: PathUri,
}

/// Captures client attachment paths before an ordered request enters the session.
pub(crate) async fn resolve_client_turn_input(
    request: TurnInputRequest,
) -> CodexResult<TurnInputRequest<ResolvedUserInput>> {
    let input = match request.input {
        TurnInput::UserInput { content, client_id } => TurnInput::UserInput {
            content: resolve_client_inputs(content).await?,
            client_id,
        },
        TurnInput::ResponseItem(item) => TurnInput::ResponseItem(item),
        TurnInput::AnnotatedResponseItem(item) => TurnInput::AnnotatedResponseItem(item),
        TurnInput::InterAgentCommunication(message) => TurnInput::InterAgentCommunication(message),
    };
    Ok(TurnInputRequest {
        input,
        user_input_extension_data: request.user_input_extension_data,
        thread_settings: request.thread_settings,
        start: request.start,
        additional_context: request.additional_context,
        responsesapi_client_metadata: request.responsesapi_client_metadata,
        trace: request.trace,
    })
}

/// Captures local media off the async executor. Inline inputs do not need a blocking task.
pub(crate) async fn resolve_client_inputs(
    content: Vec<UserInput>,
) -> CodexResult<Vec<ResolvedUserInput>> {
    let has_local_media = content.iter().any(|item| {
        matches!(
            item,
            UserInput::LocalImage { .. } | UserInput::LocalAudio { .. }
        )
    });
    let resolve = move || {
        content
            .into_iter()
            .map(ResolvedUserInput::from_client)
            .collect()
    };
    if has_local_media {
        Ok(tokio::task::spawn_blocking(resolve).await?)
    } else {
        Ok(resolve())
    }
}

/// Conduit for the bidirectional stream of messages that compose a thread
/// (formerly called a conversation) in Codex.
impl CodexThread {
    pub(crate) fn new(
        session: Arc<Session>,
        io: SessionIo,
        startup_metadata: ThreadStartupMetadata,
        rollout_path: Option<PathBuf>,
        session_source: SessionSource,
    ) -> Self {
        Self {
            session,
            io,
            residency_gate: Arc::default(),
            session_source,
            startup_metadata,
            rollout_path,
            out_of_band_elicitations: Mutex::new(OutOfBandElicitations::default()),
            _diagnostics_guard: LIVE_THREADS.track(),
        }
    }

    /// Identifies this loaded agent tree, shared by its root and native children.
    /// Loading a new tree gives it a new ID, even when reusing a persisted thread ID.
    pub fn agent_tree_id(&self) -> Uuid {
        self.session.services.local_agent_runtime.tree_id()
    }

    pub async fn submit(&self, op: Op) -> CodexResult<String> {
        self.submit_with_trace(op, /*trace*/ None).await
    }

    /// Interrupt this V3 worker and wait for its execution slot to be released.
    /// The thread can accept subsequent messages. Call from outside the worker's own tool.
    pub async fn stop_worker(&self) -> CodexResult<()> {
        self.session.ensure_stoppable_worker(&self.session_source)?;
        self.io.stop_worker().await
    }

    /// Returns the source used for registration and agent-reference resolution.
    /// Internal runtimes can have a different source in their captured session settings.
    pub fn session_source(&self) -> &SessionSource {
        &self.session_source
    }

    /// Resolves an agent reference through this thread's controller without loading it.
    pub async fn resolve_agent_reference(&self, target: &str) -> CodexResult<ThreadId> {
        self.session
            .services
            .agent_control
            .resolve(
                self.session.thread_id,
                self.session_source.parent_thread_id(),
                &self.session_source,
                target,
            )
            .await
    }

    /// Reads this thread's configured clock.
    pub fn current_time(&self) -> CodexResult<DateTime<Utc>> {
        self.session
            .services
            .time_provider
            .current_time(self.session.thread_id)
            .map_err(|error| CodexErr::Io(std::io::Error::other(error)))
    }

    /// Returns the session telemetry handle for thread-scoped production instrumentation.
    pub fn session_telemetry(&self) -> SessionTelemetry {
        self.session.services.session_telemetry.clone()
    }

    /// Schedule the same background model warmup used at startup for an idle thread.
    /// The next turn consumes the warmup through the existing startup handoff.
    /// Call after installing host services such as the thread's attestation routing.
    pub async fn prewarm(&self) {
        self.session
            .schedule_startup_prewarm(PrewarmInput::Base)
            .await;
    }

    /// Schedule an idle-thread warmup with existing history when the connection needs preparation.
    /// Sends `generate: false`; the next turn reuses the prepared response only if its prompt
    /// still extends this history and its request settings match. Uses the same handoff as `prewarm`.
    /// Also awaits the thread reattach lifecycle hook, independently of the model connection.
    pub async fn prewarm_with_history(&self) {
        self.prewarm_with_history_and_reattach_data(&ExtensionDataInit::new())
            .await;
    }

    /// Prewarm with history and pass the host's per-call data to the reattach hook.
    pub async fn prewarm_with_history_and_reattach_data(&self, reattach_data: &ExtensionDataInit) {
        let PrewarmEligibility::Eligible = self
            .session
            .schedule_startup_prewarm(PrewarmInput::History)
            .await
        else {
            return;
        };

        for contributor in self
            .session
            .services
            .extensions
            .thread_lifecycle_contributors()
        {
            contributor
                .on_thread_reattach(codex_extension_api::ThreadReattachInput {
                    session_store: &self.session.services.session_extension_data,
                    thread_store: &self.session.services.thread_extension_data,
                    reattach_data,
                })
                .await;
        }
    }

    /// Whether analytics is enabled for this thread after configuration and host overrides.
    pub fn analytics_enabled(&self) -> bool {
        self.session.services.analytics_events_client.is_enabled()
    }

    /// Looks up a live V2 tool invocation on a runtime with [`crate::HostToolInvocationLookup`].
    pub fn tool_invocation(
        &self,
        turn_id: &str,
        call_id: &str,
    ) -> CodexResult<crate::ToolInvocationContext> {
        crate::agent::host::tool_invocation(self, turn_id, call_id)
    }

    /// Creates an idle V2 child here with the invoking step's environments and live application
    /// bindings. Compatible children share the parent's exec policy.
    /// Ending the invocation or dropping this future aborts pending startup.
    /// Success publishes the idle child and transfers ownership to the host. An error or dropped
    /// future schedules cleanup of any provisional child. Already-durable history may remain.
    pub async fn create_child(
        &self,
        invocation: &crate::ToolInvocationContext,
        request: crate::ThreadCreateRequest,
        reservation: crate::HostThreadSpawnReservation,
    ) -> Result<crate::ThreadSpawnResult, crate::ThreadSpawnError> {
        crate::agent::host::create(self, invocation, request, reservation).await
    }

    /// Captures inherited settings and resolves model overrides for this live invocation.
    /// The host chooses the child's name, role, and history.
    pub async fn prepare_child(
        &self,
        invocation: &crate::ToolInvocationContext,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<crate::PreparedChildContext, crate::ThreadSpawnError> {
        crate::agent::host::prepare(self, invocation, model, reasoning_effort).await
    }

    /// The tool allowlist captured at startup, for hosts starting a child thread.
    /// `None` leaves tool selection unrestricted by this policy. An empty list allows no tools.
    pub fn allowed_tools(&self) -> Option<&[ToolName]> {
        self.session.tool_policy.allowed_tools.as_deref()
    }

    /// Returns extension-owned data attached to this thread runtime.
    pub fn thread_extension_data(&self) -> &codex_extension_api::ExtensionData {
        &self.session.services.thread_extension_data
    }

    /// Allocates context IDs on behalf of this thread.
    pub fn context_ids(&self) -> &codex_thread_context_ids::ThreadContextIds {
        &self.session.context_ids
    }

    /// Returns tools from this thread’s ready, unshared Apps MCP client.
    /// Returns an empty list if the client is absent, still starting, or uses
    /// a shared catalog. Does not start or wait for discovery.
    pub async fn apps_tools_from_mcp_client(&self) -> Vec<codex_mcp::ToolInfo> {
        self.session
            .services
            .mcp_runtime
            .apps_tools_from_mcp_client()
            .await
    }

    /// Returns data captured by the named running turn, not newer thread settings.
    pub async fn current_turn_extension_data<T>(&self, expected_turn_id: &str) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        let active = self.session.active_turn.lock().await;
        let turn = active.as_ref()?.running()?;
        if turn.turn_context.sub_id != expected_turn_id || turn.cancellation_token.is_cancelled() {
            return None;
        }
        turn.turn_context.extension_data.get::<T>()
    }

    /// Returns the model selected for the named running turn's next step, not future turns.
    /// Returns `None` if that turn is no longer running.
    pub async fn current_turn_model(&self, expected_turn_id: &str) -> Option<String> {
        let active = self.session.active_turn.lock().await;
        let turn = active.as_ref()?.running()?;
        if turn.turn_context.sub_id != expected_turn_id || turn.cancellation_token.is_cancelled() {
            return None;
        }
        Some(turn.turn_context.capture_current_model_info().slug.clone())
    }

    /// The isolation and tool restrictions actually captured at startup.
    pub fn session_isolation(&self) -> SessionIsolation {
        self.session.isolation
    }

    pub fn tool_policy(&self) -> &codex_extension_api::ToolPolicy {
        &self.session.tool_policy
    }

    pub async fn shutdown_and_wait(&self) -> CodexResult<()> {
        self.io.shutdown_and_wait().await
    }

    /// Wait until the underlying session loop has terminated.
    pub async fn wait_until_terminated(&self) {
        self.io.session_loop_termination.clone().await;
    }

    pub(crate) async fn emit_subagent_session_started(
        &self,
        client_metadata: AppServerClientMetadata,
        resumed_created_at: Option<DateTime<Utc>>,
    ) {
        let SessionSource::SubAgent(source @ SubAgentSource::ThreadSpawn { .. }) =
            &self.session_source
        else {
            return;
        };
        let config = self.config_snapshot().await;
        emit_subagent_session_started(
            &self.session.services.analytics_events_client,
            client_metadata,
            self.session.session_id(),
            self.session.thread_id(),
            config.parent_thread_id,
            config,
            source.clone(),
            resumed_created_at,
        );
    }

    pub(crate) async fn emit_thread_ready_lifecycle(&self) {
        let contributors = self
            .session
            .services
            .extensions
            .thread_lifecycle_contributors();
        // Hook-free reviewers must reach their owner without suspending after registration.
        // Otherwise cancellation can strand the registered thread before cleanup is installed.
        if contributors.is_empty() {
            return;
        }
        let (config, history_initialization, history_mode) =
            self.session.thread_ready_config().await;
        for contributor in contributors {
            contributor
                .on_thread_ready(codex_extension_api::ThreadReadyInput {
                    config: config.as_ref(),
                    session_source: &self.session_source,
                    history_initialization,
                    history_mode,
                    session_store: &self.session.services.session_extension_data,
                    thread_store: &self.session.services.thread_extension_data,
                })
                .await;
        }
    }

    pub(crate) async fn emit_thread_resume_lifecycle(&self) {
        for contributor in self
            .session
            .services
            .extensions
            .thread_lifecycle_contributors()
        {
            contributor
                .on_thread_resume(codex_extension_api::ThreadResumeInput {
                    session_store: &self.session.services.session_extension_data,
                    thread_store: &self.session.services.thread_extension_data,
                })
                .await;
        }
    }

    pub async fn emit_thread_idle_lifecycle_if_idle(&self, cause: ThreadIdleCause) {
        self.session.emit_thread_idle_lifecycle_if_idle(cause).await;
    }

    /// Checkpoint initialization without activating speculative persistence.
    pub async fn checkpoint_preparation(&self) -> std::io::Result<()> {
        self.session
            .try_ensure_rollout_materialized(PersistContext::ThreadPreparation)
            .await
    }

    #[doc(hidden)]
    pub async fn ensure_rollout_materialized(&self) {
        self.session
            .ensure_rollout_materialized(PersistContext::Standard)
            .await;
    }

    #[doc(hidden)]
    pub async fn flush_rollout(&self) -> std::io::Result<()> {
        self.session.flush_rollout().await
    }

    /// Test barrier: waits for background compaction without consuming its published result.
    /// Call after the request starts, with foreground work gated to prevent new launches.
    #[doc(hidden)]
    pub async fn wait_for_background_compaction_for_test(&self) {
        crate::session::async_compaction::wait_for_background_compaction_for_test(&self.session)
            .await;
    }

    pub async fn submit_with_trace(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
    ) -> CodexResult<String> {
        if (self.session_isolation() == SessionIsolation::Explicit
            || self.tool_policy().dynamic_tools_only)
            && matches!(op, Op::Review { .. })
        {
            return Err(CodexErr::InvalidRequest(
                "This session policy does not support delegated reviews. Use turn/start.".into(),
            ));
        }
        // Use the same admission guard as MAv2 sends, retaining it through dispatch.
        let residency_guard = if matches!(op, Op::InterAgentCommunication { .. }) {
            self.session
                .services
                .local_agent_runtime
                .pin_v2_residency(self)
                .await?
        } else {
            None
        };
        self.io
            .submit_with_trace(
                op,
                trace,
                /*parent_turn_id*/ None,
                /*root_turn_id*/ None,
                residency_guard,
                /*message_delivery*/ None,
            )
            .await
    }

    /// Waits for input activity without consuming input, following native `wait_agent` behavior.
    ///
    /// The named turn supplies any already-buffered steering input. Subsequent activity is
    /// thread-wide: ending or replacing that turn does not end this wait. Mailbox input
    /// already pending is also observed. Callers own cancellation; dropping this future
    /// does not consume input or affect execution. Each call observes independently.
    pub async fn wait_for_input_activity(
        &self,
        turn_id: &str,
        timeout: std::time::Duration,
    ) -> crate::InputWaitOutcome {
        crate::thread_input::wait_for_input_activity(&self.session, turn_id, timeout).await
    }

    /// Submits turn input without requiring the caller to inspect thread state.
    ///
    /// User input reports whether Core started or steered a turn. Agent messages
    /// report acceptance into native delivery, which can wait for a later turn.
    /// Declined input is neither recorded nor enqueued.
    /// User input, agent messages, and named standalone function-call outputs are accepted.
    /// Agent messages contain unformatted plaintext or encrypted content. Core adds
    /// the agent-message context wrapper; callers must not add it themselves.
    /// Agent messages request work here regardless of their `trigger_turn` flag.
    /// Agent messages retain the recipient's settings. Only the message and `start`
    /// options are passed to native delivery; `thread_settings`, `turn_extension_init`,
    /// `additional_context`, and `responsesapi_client_metadata` are ignored.
    pub async fn start_or_steer_turn(
        &self,
        request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
    ) -> CodexResult<TurnInputSubmission> {
        self.submit_turn_input_with_mode(request, TurnInputMode::StartOrSteer)
            .await
    }

    /// Starts a regular turn only when the thread is idle.
    ///
    /// Core declines the input without recording or enqueueing it when idle
    /// work cannot start.
    pub async fn start_turn_if_idle(
        &self,
        request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
    ) -> CodexResult<StartIfIdleSubmission> {
        match self
            .submit_turn_input_with_mode(request, TurnInputMode::StartIfIdle)
            .await?
        {
            TurnInputSubmission::Started {
                turn_id,
                root_turn_id,
                user_item_uuid,
            } => Ok(StartIfIdleSubmission::Started {
                turn_id,
                root_turn_id,
                user_item_uuid,
            }),
            TurnInputSubmission::NotSubmitted { reason } => {
                Ok(StartIfIdleSubmission::NotSubmitted { reason })
            }
            TurnInputSubmission::Steered { .. } | TurnInputSubmission::Accepted => {
                unreachable!("start-if-idle submission must start or decline")
            }
        }
    }

    /// Resolve the thread’s current Daybreak choice for this automatic goal turn.
    pub async fn start_goal_turn_if_idle(
        &self,
        request: TurnInputRequest,
    ) -> CodexResult<StartIfIdleSubmission> {
        let Some(admission) =
            crate::agent::helper_daybreak::turn::DaybreakTurnAdmission::for_goal(&self.session)
        else {
            return self.start_turn_if_idle(request).await;
        };
        let mut data = codex_extension_api::ExtensionDataInit::new();
        data.insert(admission);
        self.start_turn_if_idle(WithTurnExtensionData::new(request, data))
            .await
    }

    /// Starts a new internal continuation turn when idle, including in Plan mode.
    /// Rejects if a newer task has started, even if it has already finished.
    /// Supply an internal response item, or empty input to wake on a result already
    /// saved in history. An empty wake inherits the preceding turn's lineage
    /// and adds no message or user authorization.
    pub async fn continue_turn_if_idle(
        &self,
        request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
        expected_previous_turn_id: String,
    ) -> CodexResult<TurnInputSubmission> {
        self.submit_turn_input_with_mode(
            request,
            TurnInputMode::ContinueIfIdle {
                expected_previous_turn_id,
            },
        )
        .await
    }

    /// Resumes an interrupted regular turn only when the thread is idle.
    ///
    /// Recovery starts no new user input and preserves the turn ID that was
    /// already recorded for the interrupted turn.
    pub async fn recover_turn_if_idle(
        &self,
        request: impl Into<WithTurnExtensionData<RecoverTurnRequest>>,
    ) -> CodexResult<StartIfIdleSubmission> {
        self.ensure_execution_capacity_for_turn_start(self.session.services.agent_control.as_ref())
            .await?;
        let WithTurnExtensionData {
            request,
            turn_extension_init,
        } = request.into();
        let RecoverTurnRequest {
            turn_id,
            thread_settings,
            trace,
            prompt_cache_ttl,
            cyber_access_program,
        } = request;
        let start_options = TurnStartOptions {
            prompt_cache_ttl,
            cyber_access_program,
            ..self.session.recovered_turn_start_options(&turn_id).await
        };
        match self
            .io
            .submit_recover_turn(
                thread_settings,
                start_options,
                trace,
                turn_id,
                turn_extension_init,
            )
            .await?
        {
            TurnInputSubmission::Started {
                turn_id,
                root_turn_id,
                user_item_uuid,
            } => Ok(StartIfIdleSubmission::Started {
                turn_id,
                root_turn_id,
                user_item_uuid,
            }),
            TurnInputSubmission::NotSubmitted { reason } => {
                Ok(StartIfIdleSubmission::NotSubmitted { reason })
            }
            TurnInputSubmission::Steered { .. } | TurnInputSubmission::Accepted => {
                unreachable!("recovered turn submission must start or decline")
            }
        }
    }

    /// Stops the active unfinished root turn without recording TurnAborted or
    /// TurnComplete, so another worker can recover its original turn ID.
    ///
    /// A hosted turn can return `UnsupportedTask` while startup or input recording
    /// is in progress. It keeps running and the host can retry suspension.
    ///
    /// After stopping the root turn, fences new starts and initiates shutdown of all sessions
    /// sharing its local agent runtime. Descendant turns are interrupted and are not automatically
    /// recovered. Queued user input and outstanding approval, elicitation, or server-request
    /// waiters remain best effort and may be discarded.
    ///
    /// The session processes an accepted request even if its caller disconnects.
    /// Success confirms the root's execution has stopped, its history is flushed, and its writer
    /// is closed. It does not wait for descendant cleanup. Before transferring ownership,
    /// callers must also finish tree shutdown or fence and terminate the tree's persistence writers.
    pub async fn suspend_turn_and_shutdown(&self) -> CodexResult<SuspendTurnOutcome> {
        if self.session_source.is_non_root_agent() {
            return Err(CodexErr::UnsupportedOperation(
                "turn suspension requires the owning root thread".to_string(),
            ));
        }

        // The session owns accepted suspension, so dropping this caller cannot interrupt
        // cancellation, persistence, or writer shutdown halfway through a handoff.
        let (reply, result) = oneshot::channel();
        self.io
            .tx_sub
            .send(Box::new(Submission {
                id: new_submission_id(),
                op: Op::SuspendTurnAndShutdown { reply }.into(),
                turn_extension_init: None,
                trace: current_span_w3c_trace_context(),
                parent_turn_id: None,
                root_turn_id: None,
                residency_guard: None,
                message_delivery: None,
            }))
            .await
            .map_err(|_| CodexErr::Fatal("thread session has stopped".to_string()))?;
        let outcome = result
            .await
            .map_err(|_| CodexErr::Fatal("thread suspension reply was lost".to_string()))??;
        if matches!(&outcome, SuspendTurnOutcome::Suspended { .. }) {
            self.io.session_loop_termination.clone().await;
        }
        Ok(outcome)
    }

    /// Steers only if `expected_turn_id` is still the active regular turn.
    pub async fn steer_turn(
        &self,
        request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
        expected_turn_id: String,
    ) -> CodexResult<SteerSubmission> {
        match self
            .submit_turn_input_with_mode(request, TurnInputMode::Steer { expected_turn_id })
            .await?
        {
            TurnInputSubmission::Steered {
                turn_id,
                user_item_uuid,
                ..
            } => Ok(SteerSubmission::Steered {
                turn_id,
                user_item_uuid,
            }),
            TurnInputSubmission::NotSubmitted { reason } => {
                Ok(SteerSubmission::NotSubmitted { reason })
            }
            TurnInputSubmission::Started { .. } | TurnInputSubmission::Accepted => {
                unreachable!("steer-only submission must steer or decline")
            }
        }
    }

    async fn submit_turn_input_with_mode(
        &self,
        request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
        mode: TurnInputMode,
    ) -> CodexResult<TurnInputSubmission> {
        let WithTurnExtensionData {
            request,
            turn_extension_init,
        } = request.into();
        self.submit_resolved_turn_input_with_mode(
            WithTurnExtensionData {
                request: resolve_client_turn_input(request).await?,
                turn_extension_init,
            },
            mode,
        )
        .await
    }

    pub(crate) async fn start_or_steer_resolved_turn(
        &self,
        request: TurnInputRequest<ResolvedUserInput>,
    ) -> CodexResult<TurnInputSubmission> {
        self.submit_resolved_turn_input_with_mode(request.into(), TurnInputMode::StartOrSteer)
            .await
    }

    async fn submit_resolved_turn_input_with_mode(
        &self,
        request: WithTurnExtensionData<TurnInputRequest<ResolvedUserInput>>,
        mode: TurnInputMode,
    ) -> CodexResult<TurnInputSubmission> {
        if !matches!(mode, TurnInputMode::Steer { .. }) {
            self.ensure_execution_capacity_for_turn_start(
                self.session.services.agent_control.as_ref(),
            )
            .await?;
        }
        self.io.submit_turn_input(request, mode).await
    }

    /// Persist whether this thread is eligible for future memory generation.
    pub async fn set_thread_memory_mode(&self, mode: ThreadMemoryMode) -> anyhow::Result<()> {
        self.session.set_thread_memory_mode(mode).await
    }

    /// Injects model-visible items into the currently active turn.
    ///
    /// This is the thread-level bridge to `Session::inject_if_running` for
    /// callers that only hold a `CodexThread`.
    /// Returns the unchanged batch when there is no active turn or an item requires typed turn input.
    pub async fn inject_if_running(
        &self,
        items: Vec<ResponseItem>,
    ) -> Result<(), Vec<ResponseItem>> {
        if items
            .iter()
            .try_for_each(|item| self.session.validate_injected_response_item(item))
            .is_err()
        {
            return Err(items);
        }
        self.session.inject_if_running(items).await
    }

    /// Delivers an extension's untrusted context only to the turn that produced it.
    pub async fn inject_untrusted_context_for_turn(&self, turn_id: &str, key: &str, value: String) {
        self.session
            .inject_untrusted_context_for_turn(turn_id, key, value)
            .await;
    }

    /// Environment selections captured by the active turn, before later settings updates.
    /// Includes environments that are still starting or have failed. Hosts use this snapshot
    /// to authorize steering against every executor that the active turn selected.
    pub async fn active_turn_environment_selections(
        &self,
    ) -> Option<Vec<TurnEnvironmentSelection>> {
        let active = self.session.active_turn.lock().await;
        let turn = active.as_ref()?.running()?;
        Some(turn.turn_context.initial_environments.all_selections())
    }

    /// Returns the named running turn's current selections, including environments that are
    /// still starting or have failed. Returns `None` if that turn is no longer running.
    pub async fn current_turn_environment_selections(
        &self,
        expected_turn_id: &str,
    ) -> Option<Vec<TurnEnvironmentSelection>> {
        let active = self.session.active_turn.lock().await;
        let turn = active.as_ref()?.running()?;
        if turn.turn_context.sub_id != expected_turn_id || turn.cancellation_token.is_cancelled() {
            return None;
        }
        Some(self.session.services.turn_environments.selections())
    }

    /// Captures a regular turn only after its input is recorded. The caller must flush the rollout.
    pub async fn interrupted_turn(
        &self,
    ) -> Option<(String, TurnStartOptions, TurnEnvironmentSelection)> {
        self.session.interrupted_turn().await
    }

    /// Returns whether core owns a turn slot, including before `TurnStarted` is published.
    pub async fn has_active_turn(&self) -> bool {
        self.session.active_turn.lock().await.is_some()
    }

    /// Returns admission and turn identity from the same current-slot snapshot.
    pub async fn turn_admission_state(&self) -> TurnAdmissionState {
        let active = self.session.active_turn.lock().await;
        match active.as_ref() {
            None => TurnAdmissionState::Idle,
            Some(turn) => turn.admission(),
        }
    }

    /// Returns the current turn ID, including while its stop hook runs.
    pub async fn current_turn_id(&self) -> Option<String> {
        match self.turn_admission_state().await {
            TurnAdmissionState::Idle => None,
            TurnAdmissionState::Pending { turn_id } => turn_id,
            TurnAdmissionState::Admitted { turn_id } => Some(turn_id),
        }
    }

    /// Returns the trusted root when the expected turn is currently active.
    pub async fn active_turn_root(&self, expected_turn_id: &str) -> Option<String> {
        let active = self.session.active_turn.lock().await;
        let turn = active.as_ref()?.running()?;
        if turn.turn_context.sub_id != expected_turn_id {
            return None;
        }
        turn.turn_context.turn_metadata_state.root_turn_id()
    }

    pub async fn set_app_server_client_info(
        &self,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> ConstraintResult<()> {
        self.session
            .set_app_server_client_info(app_server_client_name, app_server_client_version)
            .await
    }

    /// Preview the settings Core would save, including the selected service tier.
    pub async fn preview_thread_settings_overrides(
        &self,
        overrides: CodexThreadSettingsOverrides,
    ) -> ConstraintResult<ThreadConfigSnapshot> {
        let updates = self.thread_settings_update(overrides);
        self.session.preview_settings(&updates).await
    }

    /// Queues settings for future turns and waits for Core to accept or reject them.
    /// Rejections are returned to the caller instead of emitted as thread errors. A host-root
    /// service-tier update also waits for local host acceptance outside Core's submission loop.
    /// A handoff error leaves the settings committed locally. Callers can retry the same tier.
    pub async fn update_thread_settings(
        &self,
        thread_settings: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    ) -> CodexResult<()> {
        let (reply, result) = oneshot::channel();
        let WithTurnExtensionData {
            request: thread_settings,
            turn_extension_init,
        } = thread_settings.into();
        self.io
            .submit(WithTurnExtensionData {
                request: Op::ThreadSettings {
                    thread_settings,
                    reply: Some(reply),
                },
                turn_extension_init,
            })
            .await?;
        result.await.unwrap_or(Err(CodexErr::InternalAgentDied))
    }

    /// Restores thread-owned mutable settings captured from another loaded runtime.
    ///
    /// Runtime replacement uses this after resume so clients keep their current thread settings
    /// rather than reverting to the original layer-backed config.
    pub async fn restore_thread_settings(
        &self,
        settings: CodexThreadSettingsOverrides,
    ) -> ConstraintResult<()> {
        let updates = self.thread_settings_update(settings);
        let commit = self.session.update_settings(updates).await?;
        if let Some(accepted) = commit.host_acceptance {
            let _ = accepted.await;
        }
        Ok(())
    }

    /// Replaces tools for subsequent model steps and future turns, preserving in-flight calls.
    /// An empty list removes all dynamic tools. Persistent threads require host opt-in
    /// so every reader can restore successful updates on resume.
    ///
    /// Once queued, stopping the caller does not cancel the update.
    /// A persistence error can leave the durable result indeterminate; retry the same replacement
    /// before continuing.
    pub async fn replace_dynamic_tools(
        &self,
        tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
    ) -> CodexResult<()> {
        let (reply, result) = oneshot::channel();
        self.io
            .submit(Op::ReplaceDynamicTools { tools, reply })
            .await?;
        result.await.unwrap_or(Err(CodexErr::InternalAgentDied))
    }

    /// Persists current settings without emitting a live settings event.
    ///
    /// Serializes snapshot capture and persistence with accepted settings updates.
    pub async fn checkpoint_thread_settings(&self) -> ThreadStoreResult<()> {
        self.session.checkpoint_thread_settings().await
    }

    fn thread_settings_update(
        &self,
        overrides: CodexThreadSettingsOverrides,
    ) -> SessionSettingsUpdate {
        let CodexThreadSettingsOverrides {
            request_country,
            turn_extension_init,
            environments: environment_requests,
            runtime_workspace_roots,
            profile_workspace_roots,
            approval_policy,
            approvals_reviewer,
            requested_approvals_reviewer,
            sandbox_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            model,
            effort,
            summary,
            service_tier,
            collaboration_mode,
            personality,
            disabled_plugin_ids,
        } = overrides;
        SessionSettingsUpdate {
            requested_approvals_reviewer,
            turn_extension_init,
            step_settings: StepSettingsUpdate {
                request_country,
                model,
                effort,
                collaboration_mode,
                reasoning_summary: summary,
                service_tier,
                personality,
                approval_policy,
                approvals_reviewer,
            },
            environments: environment_requests
                .map(|requests| requests.select(&self.session.services.selected_capability_roots)),
            runtime_workspace_roots,
            profile_workspace_roots,
            sandbox_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level,
            disabled_plugin_ids,
            ..Default::default()
        }
    }

    pub async fn next_event(&self) -> CodexResult<Event> {
        self.io.next_event().await
    }

    /// Returns the event count for a finite drain before transferring the receiver.
    ///
    /// The caller must own the only event reader until it consumes this many events.
    /// Events queued after this snapshot remain for the next reader.
    pub fn queued_event_count(&self) -> usize {
        self.io.rx_event.len()
    }

    pub async fn agent_status(&self) -> AgentStatus {
        self.io.agent_status().await
    }

    /// Returns whether the runtime has published its shutdown status.
    pub fn has_shutdown_status(&self) -> bool {
        matches!(*self.io.agent_status.borrow(), AgentStatus::Shutdown)
    }

    /// Returns whether realtime history requires a reload before this thread can accept new input.
    /// An already accepted turn may still be running.
    pub fn realtime_history_recovery_required(&self) -> bool {
        self.session.conversation.history_recovery_required()
    }

    pub async fn list_background_terminals(&self) -> Vec<BackgroundTerminalInfo> {
        self.session.list_background_terminals().await
    }

    pub async fn terminate_background_terminal(&self, process_id: i32) -> bool {
        self.session.terminate_background_terminal(process_id).await
    }

    pub(crate) fn subscribe_status(&self) -> watch::Receiver<AgentStatus> {
        self.io.agent_status.clone()
    }

    /// Returns the complete token usage snapshot currently cached for this thread.
    ///
    /// This accessor is intentionally narrower than direct session access: it lets
    /// app-server lifecycle paths replay restored usage after resume or fork without
    /// exposing broader session mutation authority. A caller that only reads
    /// `total_token_usage` would drop last-turn usage and make the v2
    /// `thread/tokenUsage/updated` payload incomplete.
    pub async fn token_usage_info(&self) -> Option<TokenUsageInfo> {
        self.session.token_usage_info().await
    }

    /// Records a context fragment without creating a new user turn boundary.
    pub(crate) async fn inject_fragment_without_turn(&self, fragment: impl ContextualUserFragment) {
        let item = ContextualUserFragment::into(fragment);
        self.session
            .inject_no_new_turn(vec![item], /*current_turn_context*/ None)
            .await;
    }

    /// Records an explicit user goal mutation without scheduling a model response.
    pub async fn record_user_goal_update(
        &self,
        update: crate::context::UserGoalUpdate,
    ) -> CodexResult<()> {
        self.session.record_user_goal_update(update).await?;
        Ok(())
    }

    /// Assess a recorded call using the reviewer selected by the host.
    pub async fn review_recorded_call(
        &self,
        tool_call: &ResponseItem,
        mode: crate::guardian_review::RecordedReviewMode,
        cancellation: &CancellationToken,
    ) -> CodexResult<crate::guardian_review::GuardianReviewResult> {
        if self.session.active_turn.lock().await.is_some() {
            return Err(CodexErr::InvalidRequest("thread has an active turn".into()));
        }
        if matches!(
            mode,
            crate::guardian_review::RecordedReviewMode::Attached(_)
        ) {
            // On resume or fork, evidence intake starts at the existing history tail.
            let (config, initialization, history_mode) = self.session.thread_ready_config().await;
            if !matches!(initialization, HistoryInitialization::New)
                || self.session_source().is_non_root_agent()
                || config.ephemeral
                || history_mode != ThreadHistoryMode::Paginated
            {
                return Err(CodexErr::InvalidRequest(
                    "Guardian V3 recorded review requires a fresh, non-ephemeral root thread with paginated history".into(),
                ));
            }
        }
        if mode.root_evidence().is_some()
            && (!self.config().await.ephemeral
                || matches!(self.session_source(), SessionSource::SubAgent(_)))
        {
            return Err(CodexErr::InvalidRequest(
                "recorded worker review requires an ephemeral non-subagent thread".into(),
            ));
        }
        let history = self.session.clone_history().await;
        crate::guardian::review_tool_call(&self.session, history, tool_call, mode, cancellation)
            .await
    }

    /// Inject raw Responses items. Plaintext agent-mail batches in a native MAv2
    /// runtime use queue-only mailbox delivery and its existing wake policy.
    /// Other batches retain history-injection semantics.
    pub fn inject_response_items(
        &self,
        items: Vec<ResponseItem>,
    ) -> BoxFuture<'_, CodexResult<()>> {
        // Keep the concrete future in core so callers don't each compile their own copy.
        Box::pin(self.inject_response_items_inner(items))
    }

    async fn inject_response_items_inner(&self, items: Vec<ResponseItem>) -> CodexResult<()> {
        let config = self.session.get_config().await;
        // Native mail can represent this shape without changing its payload. Keep
        // mixed history and multipart/encrypted items on the raw injection path.
        if !config.multi_agent_v2.disable_native_tools
            && !items.is_empty()
            && let Some(messages) = plaintext_agent_messages(&items)
            && match self.multi_agent_version() {
                Some(version) => version,
                None => self.session.resolve_multi_agent_version_for_model(
                    self.selected_model_info().await.as_ref(),
                    &config,
                ),
            }
            .uses_v2_runtime()
        {
            // Keep capacity eviction out between individual submissions. Each
            // submission retains its own pin through dispatch after this batch returns.
            let _batch_residency = self
                .session
                .services
                .local_agent_runtime
                .pin_v2_residency(self)
                .await?;
            for communication in messages {
                self.submit(Op::InterAgentCommunication {
                    communication,
                    start_options: TurnStartOptions::default(),
                })
                .await?;
            }
            return Ok(());
        }
        self.inject_response_items_with_retention(items).await
    }

    /// Inject Responses items with persisted retention policies. After the durable checkpoint,
    /// plaintext agent mail follows the same wake policy for native and hosted roots.
    pub async fn inject_response_items_with_retention(
        &self,
        items: Vec<impl Into<InjectedResponseItem>>,
    ) -> CodexResult<()> {
        let items: Vec<InjectedResponseItem> = items.into_iter().map(Into::into).collect();
        let agent_mail = items
            .iter()
            .all(|item| item.retention == ItemRetention::Unspecified)
            && plaintext_agent_messages(items.iter().map(|item| &item.item)).is_some();
        let recorded_through = self.record_injected_items(items).await?;
        self.session
            .checkpoint_client_injection(agent_mail.then_some(recorded_through))
            .await?;
        Ok(())
    }

    /// Returns the first prompt for an approved plan, recording untrusted context if needed.
    pub async fn prepare_approved_plan(
        &self,
        path: Option<&PathUri>,
        markdown: &str,
    ) -> CodexResult<String> {
        let (prompt, items) = self.session.prepare_approved_plan(path, markdown).await?;
        if !items.is_empty() {
            self.inject_response_items(items).await?;
        }
        Ok(prompt)
    }

    /// Record raw Responses API items immediately before admitting a user turn.
    ///
    /// The caller must submit the associated user input while retaining its
    /// thread-operation lock. The subsequent turn persistence includes both
    /// these items and the user input, without an independent rollout flush.
    pub async fn inject_response_items_for_turn(
        &self,
        items: Vec<ResponseItem>,
    ) -> CodexResult<()> {
        self.record_injected_items(items).await.map(|_| ())
    }

    async fn record_injected_items(
        &self,
        items: Vec<impl Into<InjectedResponseItem>>,
    ) -> CodexResult<u64> {
        if items.is_empty() {
            return Err(CodexErr::InvalidRequest(
                "items must not be empty".to_string(),
            ));
        }
        let items: Vec<InjectedResponseItem> = items.into_iter().map(Into::into).collect();
        for item in &items {
            self.session.validate_injected_response_item(&item.item)?;
        }
        Self::validate_item_retention(&items)?;
        let turn_context = self.session.history_injection_context().await?;
        self.session
            .inject_client_response_items(items, &turn_context)
            .await
    }

    fn validate_item_retention(items: &[InjectedResponseItem]) -> CodexResult<()> {
        let mut indexed_items = items.iter().enumerate();
        while let Some((index, item)) = indexed_items.next() {
            if matches!(
                item.retention,
                ItemRetention::Unspecified | ItemRetention::Default
            ) {
                continue;
            }
            let needs_call = crate::tools::output_call_id(&item.item).is_some()
                && !matches!(&item.item, ResponseItem::ToolSearchOutput { execution, .. } if execution == "server");
            if (crate::tools::input_call_id(&item.item).is_some() || needs_call)
                && !indexed_items.next().is_some_and(|(_, output)| {
                    output.retention == item.retention
                        && crate::tools::is_matching_tool_output(&item.item, &output.item)
                })
            {
                return Err(CodexErr::InvalidRequest(format!(
                    "items[{index}]: retained tool calls and outputs must be adjacent in the same request, call first, with the same retention policy"
                )));
            }
        }
        Ok(())
    }

    pub fn rollout_path(&self) -> Option<PathBuf> {
        self.rollout_path.clone()
    }

    /// Whether the latest completed sampling request in this live context reported a removal.
    /// Returns None before sampling or when that response omitted the report.
    pub async fn last_sampling_cot_removed(&self) -> Option<bool> {
        self.session.last_sampling_cot_removed().await
    }

    /// Selects a local feedback rollout without materializing an untouched thread.
    pub async fn feedback_rollout_path(&self) -> ThreadStoreResult<Option<PathBuf>> {
        match self.session.live_thread() {
            Some(thread) => thread.feedback_rollout_path().await.or_else(|error| {
                // Shutdown can close or remove the writer before its thread leaves the manager.
                // Retain the captured input; the archive reader still rejects missing files.
                self.rollout_path().map(Some).ok_or(error)
            }),
            None => Ok(None),
        }
    }

    /// Returns startup metadata without the one-time initial message replay.
    pub fn startup_metadata(&self) -> &ThreadStartupMetadata {
        &self.startup_metadata
    }

    pub(crate) fn is_running(&self) -> bool {
        !self.io.tx_sub.is_closed()
    }

    pub async fn guardian_trunk_rollout_path(&self) -> Option<PathBuf> {
        self.session
            .guardian_review_session()?
            .trunk()
            .await?
            .rollout_path()
            .await
    }

    pub async fn load_history(
        &self,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        let live_thread = self
            .session
            .live_thread_for_persistence("load history")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread.load_history(include_archived).await
    }

    pub async fn read_thread(
        &self,
        include_archived: bool,
        include_history: bool,
    ) -> ThreadStoreResult<StoredThread> {
        let live_thread = self
            .session
            .live_thread_for_persistence("read thread")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread
            .read_thread(include_archived, include_history)
            .await
    }

    pub async fn update_thread_metadata(
        &self,
        patch: ThreadMetadataPatch,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThread> {
        let live_thread = self
            .session
            .live_thread_for_persistence("update thread metadata")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread.update_metadata(patch, include_archived).await
    }

    /// Appends rollout items through the live thread so derived metadata stays in sync.
    pub async fn append_rollout_items(&self, items: &[RolloutItem]) -> ThreadStoreResult<()> {
        let live_thread = self
            .session
            .live_thread_for_persistence("append rollout items")
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        live_thread.append_items(items).await
    }

    pub fn state_db(&self) -> Option<StateDbHandle> {
        self.session.state_db()
    }

    /// Resolves the model selected for future turns using this thread's catalog and settings.
    pub async fn selected_model_info(&self) -> Arc<ModelInfo> {
        self.session.selected_model_info().await
    }

    /// Looks up a named model in the catalog selected for this thread's provider and credentials.
    pub async fn model_info(&self, model: &str, config: &ModelsManagerConfig) -> CatalogModel {
        self.session
            .services
            .models_manager
            .get_model_info(model, config)
            .await
    }

    /// Captures local settings for thread views and input ownership checks.
    /// The service tier is the configured selection. Use [`Self::config_snapshot`]
    /// when the tier must be validated against the selected model.
    pub async fn configured_snapshot(&self) -> ThreadConfigSnapshot {
        self.session.configured_snapshot().await
    }

    /// Reads display settings without materializing an execution permission profile.
    pub async fn thread_view_settings(&self) -> ThreadViewSettings {
        self.session.thread_view_settings().await
    }

    pub async fn config_snapshot(&self) -> ThreadConfigSnapshot {
        self.session.thread_config_snapshot().await
    }

    pub async fn resume_config_snapshot(&self) -> (ThreadConfigSnapshot, Option<String>) {
        self.session.resume_config_snapshot().await
    }

    /// Fail a pending command prompt when the client could not provide a decision.
    pub async fn fail_exec_approval(&self, approval_id: &str, turn_id: &str) {
        self.session.fail_exec_approval(approval_id, turn_id).await;
    }

    /// Returns the active turn's reviewer, including live updates, or the thread default.
    pub async fn approvals_reviewer_for_turn(&self, turn_id: &str) -> ApprovalsReviewer {
        if let Some((turn, settings, _, _)) = self
            .session
            .active_turn_context_and_strict_auto_review()
            .await
            && turn.sub_id == turn_id
        {
            settings.approvals_reviewer()
        } else {
            self.config_snapshot().await.approvals_reviewer
        }
    }

    /// Returns thread-owned settings suitable for rollout persistence and resume.
    pub async fn thread_settings_snapshot(&self) -> ThreadSettingsSnapshot {
        self.session.thread_settings_snapshot().await
    }

    /// Captures thread-owned settings and environment selections for runtime restoration.
    pub async fn restorable_thread_settings(&self) -> CodexThreadSettingsOverrides {
        self.session.restorable_thread_settings().await
    }

    /// Returns the MCP extensions declared by the client that created this runtime.
    pub fn client_mcp_extensions(&self) -> ClientMcpExtensions {
        self.session.services.client_mcp_extensions.clone()
    }

    /// Returns the files that supplied the thread's loaded model instructions.
    pub async fn instruction_sources(&self) -> Vec<PathUri> {
        self.session.instruction_sources().await
    }

    /// Returns loaded instruction sources rendered as legacy app-server path strings.
    pub async fn legacy_instruction_sources(&self) -> Vec<LegacyAppPathString> {
        self.instruction_sources()
            .await
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// The thread's MCP manager also owns its actor-scoped plugin and runtime auth state.
    pub fn mcp_manager(&self) -> Arc<crate::mcp::McpManager> {
        Arc::clone(&self.session.services.mcp_manager)
    }

    pub async fn config(&self) -> Arc<crate::config::Config> {
        self.session.get_config().await
    }

    /// List the thread's current hook declarations, including its selected, ready environments.
    pub fn list_hooks(&self) -> codex_hooks::HookListOutcome {
        let environments = self.session.services.turn_environments.snapshot_now();
        let sources = crate::hook_environment_executor::environment_hook_sources(
            &environments,
            /*target_environments*/ &[],
        );
        self.session.hooks().list_with_environment_hooks(sources)
    }

    /// Rebuilds the MCP projection on the next regular turn, after turn start and before
    /// tools are bound. Repeated requests coalesce without starting a background refresh.
    pub fn reproject_mcp_on_next_turn(&self) {
        self.session.reproject_mcp_on_next_turn();
    }

    /// Observes this thread's published MCP connections that match the requested config.
    pub async fn mcp_connection_statuses(
        &self,
        config: &codex_mcp::McpConfig,
    ) -> std::collections::HashMap<
        codex_mcp::McpServerKey,
        codex_protocol::mcp::McpServerConnectionStatus,
    > {
        self.session
            .services
            .mcp_runtime
            .connection_statuses(config)
            .await
    }

    /// Resolves MCP configuration and environment bindings from the same config snapshot.
    pub async fn runtime_mcp_config_and_context(
        &self,
        config: &crate::config::Config,
    ) -> (codex_mcp::McpConfig, codex_mcp::McpRuntimeContext) {
        self.session.runtime_mcp_config_and_context(config).await
    }

    /// Projects the current settings for a status read against the thread's published connections.
    pub async fn mcp_status_config_and_context(
        &self,
        config: &crate::config::Config,
    ) -> (codex_mcp::McpConfig, codex_mcp::McpRuntimeContext) {
        self.session.mcp_status_config_and_context(config).await
    }

    /// Captures the exact MCP config and environment bindings for the current thread state.
    pub async fn current_mcp_config_and_runtime_context(
        &self,
    ) -> (Arc<codex_mcp::McpConfig>, codex_mcp::McpRuntimeContext) {
        let config = self.session.get_config().await;
        let (mcp_config, runtime_context) = self.runtime_mcp_config_and_context(&config).await;
        (Arc::new(mcp_config), runtime_context)
    }

    /// Returns the selected version, or V2 when configuration enables its runtime
    /// and the first turn has yet to select a tool version.
    pub fn multi_agent_version(&self) -> Option<MultiAgentVersion> {
        self.session.multi_agent_version().or_else(|| {
            self.session
                .enabled(Feature::MultiAgentV2)
                .then_some(MultiAgentVersion::V2)
        })
    }

    /// Shares an immutable view of the live parent model context and retained host facts.
    pub async fn conversation_history_snapshot(&self) -> Arc<dyn ConversationHistorySnapshot> {
        self.session.conversation_history_snapshot().await
    }

    /// Returns the current user-authorization revision for Guardian.
    pub async fn guardian_authorization_version(&self) -> GuardianAuthorizationVersion {
        let history = self.conversation_history_snapshot().await;
        self.thread_extension_data()
            .get_or_init(GuardianReviewEvidence::default)
            .authorization_version(history.as_ref())
    }

    /// Subscribes to coalesced committed changes to this runtime's Guardian evidence.
    /// Release the watch borrow before calling Core or awaiting other work.
    pub fn subscribe_guardian_evidence_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.thread_extension_data()
            .get_or_init(GuardianReviewEvidence::default)
            .changes
            .subscribe()
    }

    /// Captures root originals and authorization before request-size preparation. A configured
    /// host provider's failure is returned rather than treated as absent evidence.
    pub async fn guardian_root_snapshot(&self) -> CodexResult<Option<GuardianRootSnapshot>> {
        self.session.guardian_root_snapshot().await
    }

    /// Refresh the thread's layer-backed user config state from a caller-supplied
    /// config snapshot. Thread-scoped layers and session-static settings remain
    /// unchanged. A stale owner requires reloading from the current config before retrying.
    pub async fn refresh_runtime_config(
        &self,
        expected_config: Arc<crate::config::Config>,
        next_config: crate::config::Config,
    ) -> ConfigRefreshOutcome {
        Box::pin(
            self.session
                .refresh_runtime_config(expected_config, next_config),
        )
        .await
    }

    /// Revokes enterprise MCP authority from the current owner after a failed reload.
    pub async fn disable_mcp_enterprise_auth(&self) {
        self.session.disable_mcp_enterprise_auth().await;
    }

    /// Refresh managed Guardian policy for future turns without changing MCP state.
    /// Session and user policy fallbacks remain pinned until their own reload.
    pub async fn refresh_guardian_policy(
        &self,
        snapshot: &codex_config::GuardianPolicySnapshot,
    ) -> ConfigRefreshOutcome {
        self.session.refresh_guardian_policy(snapshot).await
    }

    /// Refresh MCP configuration, managed requirements, and session plugin and app overrides.
    /// An omitted section preserves its current overrides. An empty map restores inheritance.
    /// A stale owner requires reloading from the current config before retrying.
    pub async fn refresh_mcp_config(
        &self,
        expected_config: Arc<crate::config::Config>,
        next_config: crate::config::Config,
    ) -> ConfigRefreshOutcome {
        Box::pin(
            self.session
                .refresh_mcp_config(expected_config, next_config),
        )
        .await
    }

    /// Publishes MCP and plugin settings before input admission, delaying prewarm until
    /// the next regular turn has applied its environment selection. An active turn
    /// can still reconcile the published settings at its next step.
    pub async fn refresh_mcp_config_for_turn(
        &self,
        expected_config: Arc<crate::config::Config>,
        next_config: crate::config::Config,
    ) -> ConfigRefreshOutcome {
        Box::pin(
            self.session
                .refresh_mcp_config_for_turn(expected_config, next_config),
        )
        .await
    }

    /// Invalidates this thread's executor DiscoveryV2 inventory. The next discovery
    /// consumer reloads it; unchanged turns and other reads share the cached inventory.
    /// Environment/session, cwd, and sandbox changes also trigger discovery independently.
    pub fn invalidate_executor_discovery(&self) {
        self.session.invalidate_executor_discovery(|cache| {
            cache.invalidate_discovery(/*session*/ None)
        });
    }

    /// Refresh plugins using this session's reconciliation setting.
    pub fn invalidate_executor_plugins(&self) {
        self.session
            .invalidate_executor_discovery(|cache| cache.invalidate_plugins(/*session*/ None));
    }

    /// Refreshes this thread's Apps tools before returning their runtime state.
    pub async fn refresh_codex_apps_tools(
        &self,
    ) -> anyhow::Result<codex_mcp::CodexAppsToolSnapshot> {
        self.session.refresh_codex_apps_tools().await
    }

    /// Populate the initial cloud skill and plugin catalogs using the current resource keys.
    /// Waits for discovery in progress. A regular step or explicit refresh supersedes this
    /// request, even if the refresh is still queued. Later steps handle failed discovery.
    pub async fn ensure_cloud_catalogs(&self) -> anyhow::Result<()> {
        self.session.ensure_cloud_catalogs().await
    }

    /// Refreshes cloud plugin and skill catalogs before input admission, without starting a turn.
    /// Serializes publication with step preparation and queues MCP prewarm as plugins are published.
    /// Accepts complete or partial catalogs; failed discovery remains retryable.
    /// Dropping this future or shutting down the session cancels the refresh.
    pub async fn refresh_cloud_plugins(
        &self,
        policy: CloudCatalogRefreshPolicy,
    ) -> anyhow::Result<()> {
        match policy {
            CloudCatalogRefreshPolicy::Standard => self.session.refresh_cloud_plugins().await,
            CloudCatalogRefreshPolicy::ExtendWhileIdle { budget } => {
                self.session.prewarm_cloud_plugins_while_idle(budget).await
            }
        }
    }

    /// Ends the idle extension when the host schedules a newer catalog refresh.
    pub fn end_cloud_plugin_prewarm_idle(&self) {
        self.session.end_cloud_plugin_prewarm_idle();
    }

    /// Returns the environments configured for future turns.
    pub async fn environment_selections(&self) -> Vec<TurnEnvironmentSelection> {
        self.session.configured_environment_selections().await
    }

    /// Installs resolved environment configuration and capability roots on this thread.
    pub async fn environment_ready(
        &self,
        selection: &TurnEnvironmentSelection,
        config: EnvironmentConfig,
    ) -> CodexResult<()> {
        self.session.environment_ready(selection, config).await
    }

    /// Fails this thread's pending environment without affecting other attached threads.
    pub async fn environment_failed(
        &self,
        selection: &TurnEnvironmentSelection,
        error: String,
    ) -> CodexResult<()> {
        self.session.environment_failed(selection, error).await
    }

    /// Passively inspects the selected capability roots whose environments are ready now.
    pub fn inspect_selected_capability_roots(&self) -> SelectedCapabilityRootsStatus {
        self.session.inspect_selected_capability_roots()
    }

    pub async fn read_mcp_resource(
        &self,
        server: &str,
        environment_id: Option<&str>,
        params: ReadResourceRequestParams,
    ) -> anyhow::Result<serde_json::Value> {
        self.session.refresh_mcp_if_dirty().await;
        let result = self
            .session
            .services
            .mcp_runtime
            .latest_read_resource(server, environment_id, params)
            .await?;

        Ok(serde_json::to_value(result)?)
    }

    /// Inspects one server through this thread's current MCP connection.
    pub async fn mcp_server_status_snapshot(
        &self,
        server: &str,
        environment_id: Option<&str>,
        detail: codex_mcp::McpSnapshotDetail,
        expected_registration: Option<&codex_mcp::ResolvedMcpServer>,
    ) -> anyhow::Result<(
        Arc<codex_mcp::McpConfig>,
        codex_mcp::McpServerStatusSnapshot,
    )> {
        self.session.refresh_mcp_if_dirty().await;
        let runtime_context = self.session.current_mcp_runtime_context().await;
        self.session
            .services
            .mcp_runtime
            .server_status_snapshot(
                server,
                environment_id,
                detail,
                expected_registration,
                &runtime_context,
            )
            .await
    }

    /// Selects the page's reusable connections without waiting for them to finish starting.
    pub async fn select_mcp_status_servers(
        &self,
        config: &codex_mcp::McpConfig,
        auth: Option<&codex_login::CodexAuth>,
        keys: &std::collections::HashSet<codex_mcp::McpServerKey>,
        context: &codex_mcp::McpRuntimeContext,
    ) -> Option<codex_mcp::McpStatusSelection> {
        self.session
            .services
            .mcp_runtime
            .select_status_servers(config, auth, keys, context)
            .await
    }

    /// Reads an app resource using the current authority of its originating tool call.
    pub async fn read_mcp_resource_for_call(
        &self,
        call_id: &str,
        params: ReadResourceRequestParams,
    ) -> anyhow::Result<serde_json::Value> {
        self.session.refresh_mcp_if_dirty().await;
        let result = self
            .session
            .services
            .mcp_runtime
            .read_resource_for_call(self.session.thread_id, call_id, params)
            .await?;

        Ok(serde_json::to_value(result)?)
    }

    pub async fn start_mcp_event_stream(
        &self,
        name: &str,
        arguments: serde_json::Value,
        meta: Option<serde_json::Value>,
    ) -> anyhow::Result<codex_mcp::McpEventStream> {
        let meta = match meta.as_ref() {
            Some(serde_json::Value::Object(meta)) => Some(meta),
            Some(other) => {
                anyhow::bail!("MCP event request _meta must be a JSON object, got {other}")
            }
            None => None,
        };
        let _ = self.session.services.auth_manager.auth().await;
        self.session.refresh_mcp_if_dirty().await;
        codex_mcp::McpResourceClient::new(Arc::clone(&self.session.services.mcp_runtime))
            .open_event_stream(name, &arguments, meta)
            .await
    }

    pub async fn call_mcp_tool(
        &self,
        server: &str,
        environment_id: Option<&str>,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
    ) -> anyhow::Result<CallToolResult> {
        // Direct calls skip the model's per-action approval checks.
        if server == codex_mcp::CODEX_APPS_MCP_SERVER_NAME
            && self
                .thread_extension_data()
                .get::<crate::DenyUserReviewedAppActions>()
                .is_some()
        {
            return Ok(CallToolResult::from_error_text(
                "Direct app tool calls are unavailable on this thread.".into(),
            ));
        }
        self.session.refresh_mcp_if_dirty().await;
        if crate::search_mcp::can_route_to_web_run(
            server,
            tool,
            meta.as_ref()
                .and_then(serde_json::Value::as_object)
                .and_then(crate::search_mcp::request_resource_uri),
        ) {
            crate::search_mcp::check_raw_web_run(&self.session).await?;
        }
        self.session
            .services
            .mcp_runtime
            .latest_call_tool_without_attribution(server, environment_id, tool, arguments, meta)
            .await
    }

    pub fn enabled(&self, feature: Feature) -> bool {
        self.session.enabled(feature)
    }

    pub async fn increment_out_of_band_elicitation_count(&self) -> CodexResult<i64> {
        // Publish the pause before idle eviction can inspect this runtime.
        let _pin = self
            .session
            .services
            .local_agent_runtime
            .pin_v2_residency(self)
            .await?;
        let mut elicitations = self.out_of_band_elicitations.lock().await;
        let incremented = elicitations.count.checked_add(1).ok_or_else(|| {
            CodexErr::Fatal("out-of-band elicitation count overflowed".to_string())
        })?;
        if elicitations.count == 0 {
            elicitations.registration = Some(self.session.services.elicitations.register());
        }
        elicitations.count = incremented;
        Ok(incremented)
    }

    pub async fn decrement_out_of_band_elicitation_count(&self) -> CodexResult<i64> {
        let mut elicitations = self.out_of_band_elicitations.lock().await;
        if elicitations.count == 0 {
            return Err(CodexErr::InvalidRequest(
                "out-of-band elicitation count is already zero".to_string(),
            ));
        }

        elicitations.count -= 1;
        if elicitations.count == 0 {
            elicitations.registration = None;
        }
        Ok(elicitations.count)
    }

    pub(crate) async fn ensure_execution_capacity_for_turn_start(
        &self,
        control: &dyn AgentControl,
    ) -> CodexResult<()> {
        // The host checks and reserves capacity when the task starts.
        if self.session.host_turn_admission().is_some() {
            return Ok(());
        }
        if self.session.active_turn.lock().await.is_some() {
            return Ok(());
        }
        let config = self.session.get_config().await;
        let multi_agent_version = self
            .multi_agent_version()
            .unwrap_or_else(|| config.multi_agent_version_from_features());
        control.check_turn_admission(multi_agent_version, &self.session_source)
    }
}
