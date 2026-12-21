//! App-server session facade used by the TUI event loop.
//!
//! This module owns the typed JSON-RPC calls needed by the TUI and keeps
//! request/response plumbing out of `App` and `ChatWidget`.

pub(crate) mod account;
mod cloud_fork;
pub(crate) use account::SessionAccount;
#[cfg(test)]
#[path = "app_server_session/cloud_project_tests.rs"]
mod cloud_project_tests;
mod daybreak_api_key_compat;
mod events;
mod external_agent_config;
pub(crate) mod fs;
mod history;
mod models;
mod network_policy;
pub(crate) use network_policy::NetworkPolicy;
pub(crate) mod provider_selection;
#[cfg(test)]
#[path = "app_server_session/provider_selection_tests.rs"]
mod provider_selection_tests;
mod read_state;
mod realtime;
mod rollout_history;
pub(crate) use read_state::unread_revision;
pub(crate) use rollout_history::PreparedNavigation;
mod side_chat_history;
use side_chat_history::side_context_checkpoint;
mod launch_overrides;
mod startup_launch;
mod statusline;
mod thread_list;
pub(crate) mod user_message_submission;
mod web_search;

#[cfg(test)]
#[path = "app_server_session/collaboration_catalog_tests.rs"]
mod collaboration_catalog_tests;

pub(crate) use events::AppServerSessionEvent;
pub(crate) use history::CloudSteerReceipts;
pub(crate) use history::HISTORY_ITEM_PAGE_LIMIT;
pub(crate) use history::HISTORY_ITEM_SCAN_LIMIT;
pub(crate) use history::HistoryHydrationScope;
pub(crate) use history::INITIAL_HISTORY_TURN_LIMIT;
pub(crate) use history::IncompleteExport;
pub(crate) use history::thread_items_page_params;
pub(crate) use models::ModelQuery;
pub(crate) use models::list_models;
pub(crate) use side_chat_history::SideChat;
pub(crate) use side_chat_history::side_chat_prompt_preview;
pub(crate) use startup_launch::ProviderModelFallback;
pub(crate) use startup_launch::StartupApprovalPolicy;
pub(crate) use startup_launch::StartupApprovalsReviewer;
pub(crate) use startup_launch::StartupLaunchChoices;
use startup_launch::StartupSandbox;
pub(crate) use thread_list::CLOUD_ORIGINATORS;
pub(crate) use thread_list::discovery_originators;

use crate::app_event::PermissionProfileSelection;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::FeedbackAudience;
use crate::dynamic_tools_mcp::DynamicToolMcpServer;
use crate::dynamic_tools_mcp::ThreadToolTransport;
use crate::legacy_core::config::Config;
use crate::local_settings::LocalSettings;
use crate::service_tier_resolution;
use crate::session_state::ConfirmedPermissions;
use crate::session_state::MessageHistoryMetadata;
use crate::session_state::ThreadSessionState;
use crate::status::StatusAccountDisplay;
use crate::status::plan_type_display_name;
use crate::terminal_visualization_instructions::with_terminal_visualization_instructions;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::AppServerPath;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::Account;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::AuthMode;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::ConfigRequirementsReadResponse;
use codex_app_server_protocol::ConfigWriteResponse;
use codex_app_server_protocol::GetAccountParams;
use codex_app_server_protocol::GetAccountRateLimitsResponse;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::LogoutAccountResponse;
use codex_app_server_protocol::MemoryResetResponse;
use codex_app_server_protocol::Model as ApiModel;
use codex_app_server_protocol::NewThreadModelDefaults;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ReviewDelivery;
use codex_app_server_protocol::ReviewStartParams;
use codex_app_server_protocol::ReviewStartResponse;
use codex_app_server_protocol::ReviewTarget;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::SkillsListParams;
use codex_app_server_protocol::SkillsListResponse;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadApproveGuardianDeniedActionParams;
use codex_app_server_protocol::ThreadApproveGuardianDeniedActionResponse;
use codex_app_server_protocol::ThreadArchiveParams;
use codex_app_server_protocol::ThreadArchiveResponse;
use codex_app_server_protocol::ThreadBackgroundTerminal;
use codex_app_server_protocol::ThreadBackgroundTerminalsCleanParams;
use codex_app_server_protocol::ThreadBackgroundTerminalsCleanResponse;
use codex_app_server_protocol::ThreadBackgroundTerminalsListParams;
use codex_app_server_protocol::ThreadBackgroundTerminalsListResponse;
use codex_app_server_protocol::ThreadCompactStartParams;
use codex_app_server_protocol::ThreadCompactStartResponse;
use codex_app_server_protocol::ThreadDeleteParams;
use codex_app_server_protocol::ThreadDeleteResponse;
use codex_app_server_protocol::ThreadForkParams;
use codex_app_server_protocol::ThreadForkResponse;
use codex_app_server_protocol::ThreadGoalClearParams;
use codex_app_server_protocol::ThreadGoalClearResponse;
use codex_app_server_protocol::ThreadGoalGetParams;
use codex_app_server_protocol::ThreadGoalGetResponse;
use codex_app_server_protocol::ThreadGoalSetParams;
use codex_app_server_protocol::ThreadGoalSetResponse;
use codex_app_server_protocol::ThreadGoalStatus;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadInjectItemsParams;
use codex_app_server_protocol::ThreadInjectItemsResponse;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadLoadedListParams;
use codex_app_server_protocol::ThreadLoadedListResponse;
use codex_app_server_protocol::ThreadMemoryMode;
use codex_app_server_protocol::ThreadMemoryModeSetParams;
use codex_app_server_protocol::ThreadMemoryModeSetResponse;
use codex_app_server_protocol::ThreadMetadataGitInfoUpdateParams;
use codex_app_server_protocol::ThreadMetadataUpdateParams;
use codex_app_server_protocol::ThreadMetadataUpdateResponse;
use codex_app_server_protocol::ThreadPrepareApprovedPlanParams;
use codex_app_server_protocol::ThreadPrepareApprovedPlanResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSetNameParams;
use codex_app_server_protocol::ThreadSetNameResponse;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadSettingsUpdateResponse;
use codex_app_server_protocol::ThreadShellCommandParams;
use codex_app_server_protocol::ThreadShellCommandResponse;
use codex_app_server_protocol::ThreadSource;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadStartSource;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadStatusChangedNotification;
use codex_app_server_protocol::ThreadUnarchiveParams;
use codex_app_server_protocol::ThreadUnarchiveResponse;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::TurnSteerParams;
use codex_app_server_protocol::TurnSteerResponse;
use codex_app_server_protocol::UserInput;
use codex_context_fragments::SideConversationPolicy;
use codex_otel::TelemetryAuthMode;
use codex_protocol::ThreadId;
use codex_protocol::approvals::GuardianAssessmentEvent;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelAvailabilityNux;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelServiceTier;
use codex_protocol::openai_models::ModelUpgrade;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::SubAgentSource;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::LegacyAppPathStringError;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::Platform;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use futures::FutureExt;
use futures::future::Either;
use futures::future::RemoteHandle;
pub(crate) use launch_overrides::LaunchOverrides;
pub(crate) use launch_overrides::launch_value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub(crate) const EXTERNAL_AGENT_CONFIG_IMPORT_IN_PROGRESS_MESSAGE: &str = "A previous external agent import is still running. Wait for it to finish before importing again.";
const THREAD_SETTINGS_UPDATE_METHOD: &str = "thread/settings/update";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ForkGoalContinuation {
    StartIfIdle,
    DeferUntilNextTurn,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ForkPermissionMode {
    InheritSaved,
    Launch(crate::resume_permissions::ForkPermissions),
    Worktree(Option<codex_protocol::config_types::ApprovalsReviewer>),
    OverrideFromCurrentConfig,
}

enum EmptyCatalogFallback {
    Error,
    ManagedNewThread,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ForkPresentation {
    Regular,
    SideConversation(SideChatStorage),
}

pub(crate) const SIDE_CHAT_SOURCE: &str = codex_protocol::protocol::ThreadSource::TUI_SIDE_CHAT;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SideChatStorage {
    Temporary,
    Attached,
}

impl SideChatStorage {
    fn policy(self) -> SideConversationPolicy {
        match self {
            Self::Temporary => SideConversationPolicy::Temporary,
            Self::Attached => SideConversationPolicy::Attached,
        }
    }

    pub(crate) fn configure_fork(self, config: &mut Config) {
        config.ephemeral = self == Self::Temporary;
        config.developer_instructions = Some(
            self.policy()
                .instructions(config.developer_instructions.as_deref()),
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ForkConfigSource<'a> {
    Local,
    Directory,
    Session(Option<&'a ConfirmedPermissions>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ThreadHistorySupport {
    Paginated,
    LegacyOnly,
}

fn bootstrap_request_error(context: &'static str, err: TypedRequestError) -> color_eyre::Report {
    let message = format!("{context}: {err}");
    color_eyre::Report::new(err).wrap_err(message)
}

pub(crate) fn is_detached_cloud_thread_read(error: &TypedRequestError) -> bool {
    matches!(error, TypedRequestError::Server { method, source }
        if method == "thread/read"
            && source.message == "Open this cloud conversation before reading its transcript.")
}

pub(crate) fn is_method_not_found(error: &TypedRequestError) -> bool {
    let TypedRequestError::Server { method, source } = error else {
        return false;
    };
    // Older servers report an unknown method as an invalid request during deserialization.
    source.code == JSONRPC_METHOD_NOT_FOUND
        || (source.code == JSONRPC_INVALID_REQUEST
            && source.message.contains(method.as_str())
            && (source.message.contains("unknown variant")
                || source.message.contains("unknown method")))
}

pub(crate) fn is_history_pagination_unsupported(source: &JSONRPCErrorError) -> bool {
    if source.code == JSONRPC_METHOD_NOT_FOUND {
        return true;
    }

    if !matches!(
        source.code,
        JSONRPC_INVALID_REQUEST | JSONRPC_INVALID_PARAMS
    ) {
        return false;
    }

    let message = source.message.to_ascii_lowercase();
    [
        "historymode",
        "history mode",
        "excludeturns",
        "exclude turns",
        "thread/turns/list",
        "thread/items/list",
    ]
    .into_iter()
    .any(|field| message.contains(field))
        || (message.contains("paginated")
            && ["unknown variant", "unsupported variant", "invalid enum"]
                .into_iter()
                .any(|error| message.contains(error)))
}

pub(crate) async fn request_thread_start_with_history_fallback(
    request_handle: &AppServerRequestHandle,
    mut request_id: RequestId,
    mut params: ThreadStartParams,
) -> std::result::Result<(ThreadStartResponse, ThreadHistorySupport, bool), TypedRequestError> {
    let mut history_support = ThreadHistorySupport::Paginated;
    loop {
        match request_handle
            .request_typed(ClientRequest::ThreadStart {
                request_id,
                params: params.clone(),
            })
            .await
        {
            Ok(response) => {
                let task_tools_available = params.dynamic_tools.is_some()
                    || params
                        .config
                        .as_ref()
                        .is_some_and(|config| config.contains_key("mcp_servers.codex_tui"));
                return Ok((response, history_support, task_tools_available));
            }
            Err(TypedRequestError::Server { source, .. })
                if params.history_mode.is_some() && is_history_pagination_unsupported(&source) =>
            {
                params.history_mode = None;
                history_support = ThreadHistorySupport::LegacyOnly;
                request_id = RequestId::String(format!("legacy-thread-start-{}", Uuid::new_v4()));
            }
            Err(TypedRequestError::Server { source, .. })
                if params.dynamic_tools.is_some()
                    && matches!(
                        source.code,
                        JSONRPC_INVALID_REQUEST | JSONRPC_INVALID_PARAMS
                    )
                    && {
                        let message = source.message.to_ascii_lowercase();
                        ["dynamictools", "dynamic tool", "namespace", "inputschema"]
                            .into_iter()
                            .any(|field| message.contains(field))
                    } =>
            {
                tracing::warn!(
                    error = %source.message,
                    "app server does not support TUI dynamic tools; starting without them"
                );
                params.dynamic_tools = None;
                request_id = RequestId::String(format!("legacy-thread-start-{}", Uuid::new_v4()));
            }
            Err(err) => return Err(err),
        }
    }
}

pub(crate) fn is_method_unsupported(source: &JSONRPCErrorError, method: &str) -> bool {
    source.code == JSONRPC_METHOD_NOT_FOUND
        || (source.code == JSONRPC_INVALID_REQUEST && source.message.contains(method))
}

/// Data collected during the TUI bootstrap phase that the main event loop
/// needs to configure the UI, telemetry, and initial rate-limit prefetch.
///
/// Rate-limit snapshots are intentionally **not** included here; they are
/// fetched asynchronously after bootstrap returns so that the TUI can render
/// its first frame without waiting for the rate-limit round-trip.
#[derive(Clone)]
pub(crate) struct AppServerBootstrap {
    pub(crate) duration: Duration,
    pub(crate) account_email: Option<String>,
    pub(crate) auth_mode: Option<TelemetryAuthMode>,
    pub(crate) status_account_display: Option<StatusAccountDisplay>,
    pub(crate) plan_type: Option<codex_protocol::account::PlanType>,
    /// Whether the configured model provider needs OpenAI-style auth. Combined
    /// with `has_chatgpt_account` to decide if a startup rate-limit prefetch
    /// should be fired.
    pub(crate) requires_openai_auth: bool,
    /// Cloud supplies its model when it starts or resumes a thread.
    pub(crate) default_model: Option<String>,
    pub(crate) feedback_audience: FeedbackAudience,
    pub(crate) has_chatgpt_account: bool,
    pub(crate) catalog_provider: Option<String>,
    pub(crate) available_models: Vec<ModelPreset>,
    pub(crate) collaboration_modes: Vec<codex_protocol::config_types::CollaborationModeMask>,
    pub(crate) allowed_approval_policies: Option<Vec<AskForApproval>>,
    pub(crate) required_statusline_enabled: Option<bool>,
}

#[derive(Debug)]
pub(crate) struct AttachmentMetadata {
    // Keep a successful resume visible to background cleanup while this
    // attachment waits for the UI to install it or release its subscription.
    _resume_lock: Option<ResumeLock>,
    pagination: Option<history::ThreadHistoryPagination>,
    unread_revision: Option<String>,
    history_support: ThreadHistorySupport,
    task_tools: bool,
    side_chat_fork_name: Option<Option<String>>,
    pub(crate) subscribed: bool,
}

/// A saved chat owns its provisional subscription until the UI installs or
/// discards it. A successful foreground resume takes precedence over that claim.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ResumeClaim {
    #[default]
    Unclaimed,
    SavedChat,
    Foreground,
}

pub(crate) type ResumeLock<T = ResumeClaim> = Arc<tokio::sync::Mutex<T>>;

/// Serialize subscription changes for one thread without blocking other threads.
#[derive(Debug, Default)]
pub(crate) struct ResumeLocks<T = ResumeClaim> {
    locks: Mutex<HashMap<ThreadId, ResumeLock<T>>>,
}

impl<T: Default> ResumeLocks<T> {
    pub(crate) fn for_thread(&self, id: ThreadId) -> ResumeLock<T> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(id).or_default())
    }
}

/// For non-Cloud sessions this only queues an ID on the backend worker and reads its status.
/// Keep dispatch tied to the input loop. A detached send could race a foreground reattachment.
pub(crate) struct BlankUnsubscribe(futures::future::BoxFuture<'static, Result<()>>);

impl BlankUnsubscribe {
    pub(crate) fn poll(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
        self.0.as_mut().poll(cx)
    }
}

pub(crate) struct AppServerSession {
    backend_id: crate::backend_id::BackendId,
    /// Owns events and the connection lifetime for live sessions. Request-only views share the
    /// request handle below and have no connection owner.
    connection_owner: Option<AppServerClient>,
    pub(crate) network_policy: Option<NetworkPolicy>,
    request_handle: AppServerRequestHandle,
    #[cfg(all(test, windows))]
    pub(crate) disable_local_desktop: bool,
    request_id_namespace: Option<Uuid>,
    next_request_id: i64,
    automatic_name_writes: HashMap<ThreadId, Arc<Semaphore>>,
    // Blocking page layout can outlive an evicted row. Bound it across all views of this connection.
    cloud_layout_slots: Arc<Semaphore>,
    pub(crate) resume_locks: Arc<ResumeLocks>,
    // A background worker can wait for the event loop to register its thread.
    // Foreground resumes must never wait on that same worker.
    pub(crate) background_resumes: Arc<ResumeLocks<bool>>,
    pub(crate) folder_reads: Arc<Semaphore>,
    /// Newly forked saved side chats and the names their first direct turn may replace.
    pub(crate) side_chat_fork_names: HashMap<ThreadId, Option<String>>,
    /// The newest docked replay refresh on this connection.
    pub(crate) pending_side_skills_refresh: Option<Uuid>,
    history_pagination: HashMap<ThreadId, history::ThreadHistoryPagination>,
    pub(crate) preparing_saved_chat: bool,
    pub(crate) attachment_subscribed: Option<bool>,
    attachment_resume_lock: Option<ResumeLock>,
    pub(crate) focused_conversation: Option<ThreadId>,
    pub(crate) attempted_revision: Option<String>,
    pub(crate) frozen_receipt: Option<(ThreadId, String)>,
    pub(crate) unread_revisions: HashMap<ThreadId, String>,
    task_tool_threads: HashSet<ThreadId>,
    task_tool_capabilities_dir: Option<AbsolutePathBuf>,
    pub(crate) task_search: crate::task_mentions::TaskSearch,
    remote_cwd_override: Option<PathBuf>,
    thread_params_mode: ThreadParamsMode,
    /// Explicit CLI provider selection, distinct from resolved configuration defaults.
    pub(crate) model_provider_override: Option<String>,
    history_support: ThreadHistorySupport,
    pub(crate) thread_settings_update_supported: bool,
    cloud_turn_settings: user_message_submission::PendingCloudTurnSettings,
    pub(crate) chatgpt_identity: Option<(String, String)>,
    pub(crate) catalogs: crate::model_catalog::ProviderCatalogs,
    server_service_tiers: service_tier_resolution::ServerServiceTiers,
    // Compare fresh launches to the config that supplied the cached catalog, even after /new.
    catalog_override: Option<Arc<codex_protocol::openai_models::ModelsResponse>>,
    prefetched_model_list: Option<RemoteHandle<Result<models::StartupModels>>>,
    daybreak_api_key_compat: Arc<tokio::sync::Semaphore>,
    managed_new_thread_defaults: Option<NewThreadModelDefaults>,
    pub(crate) model_upgrades_blocked: bool,
    pub(crate) save_pinned: bool,
    external_agent_config_import_id: Mutex<Option<String>>,
    dynamic_tool_mcp: Option<Arc<DynamicToolMcpServer>>,
}

/// An automatic save holds the gate only while writing, so a manual rename can skip a slow read.
pub(crate) struct AutomaticThreadName {
    session: AppServerSession,
    thread_id: ThreadId,
    gate: Arc<Semaphore>,
    expected_name: Option<String>,
}

impl AutomaticThreadName {
    pub(crate) async fn save(mut self, title: String, cancellation: &CancellationToken) {
        let read = async {
            if let AppServerRequestHandle::Cloud(handle) = &self.session.request_handle
                && let Some(result) = handle
                    .read_native_thread_name(&self.thread_id.to_string())
                    .await
            {
                return Ok(result?);
            }
            let thread = self
                .session
                .thread_read(self.thread_id, /*include_turns*/ false)
                .await?;
            Ok::<_, color_eyre::Report>(thread.name)
        };
        let Some(Ok(saved_name)) = cancellation.run_until_cancelled(read).await else {
            return;
        };
        if saved_name != self.expected_name {
            return;
        }
        let Ok(_permit) = self.gate.acquire().await else {
            return;
        };
        if cancellation.is_cancelled() {
            return;
        }
        let result = if let AppServerRequestHandle::Cloud(handle) = &self.session.request_handle
            && let Some(result) = handle
                .save_native_thread_name(ThreadSetNameParams {
                    thread_id: self.thread_id.to_string(),
                    name: title.clone(),
                })
                .await
        {
            result
        } else {
            self.session.thread_set_name(self.thread_id, title).await
        };
        if let Err(error) = result {
            tracing::debug!(%error, "failed to apply generated thread title");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadParamsMode {
    Embedded,
    Remote,
    /// Native hosted sessions own their execution settings and workspace.
    Cloud,
}

/// Identifies which side supplies execution settings for a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadSettingsOwner {
    /// The client may send its configured settings as request overrides.
    Client,
    /// The server retains its settings unless changed through a dedicated API.
    Server,
}

/// Determines where model settings come from when resuming a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResumeModelSettings {
    /// Forward independently selected launch settings.
    Launch {
        model: Option<String>,
        effort: Option<serde_json::Value>,
    },
    /// Omits those overrides so app-server restores the settings saved with the thread.
    RestoreFromThread,
    /// The picker can select a directory, but launch flags belong to the initial conversation.
    Navigate,
    /// Rejoins a loaded thread without changing any of its existing settings.
    PreserveExistingThread,
    /// Reconnect a conversation, restoring launch search on a cold daemon.
    Reconnect,
    /// Restore the saved settings and reapply the side-chat instructions on cold resume.
    PreserveSideConversation,
}

impl ThreadParamsMode {
    pub(crate) fn settings_owner(self) -> ThreadSettingsOwner {
        match self {
            Self::Embedded | Self::Remote => ThreadSettingsOwner::Client,
            Self::Cloud => ThreadSettingsOwner::Server,
        }
    }

    fn workspace_roots_from_config(self, config: &Config) -> Option<Vec<LegacyAppPathString>> {
        // A remote server owns its workspace roots. A client config can only hold local paths.
        match self {
            Self::Embedded => Some(LegacyAppPathString::from_abs_paths(&config.workspace_roots)),
            Self::Remote | Self::Cloud => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SidebarFork {
    pub(crate) thread: AppServerStartedThread,
    pub(crate) boundary: Result<(), String>,
    pub(crate) inherited_profile: bool,
    pub(crate) storage: SideChatStorage,
    legacy: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct AppServerStartedThread {
    pub(crate) session: ThreadSessionState,
    pub(crate) turns: Vec<Turn>,
    pub(crate) blocks_direct_input: bool,
    pub(crate) task_tools_available: bool,
}

/// Recognize typed server errors without depending on wording or an older server's behavior.
pub(crate) fn model_provider_error(
    error: &color_eyre::eyre::Report,
) -> Option<codex_app_server_protocol::ModelProviderError> {
    error.chain().find_map(|cause| {
        let codex_app_server_client::TypedRequestError::Server { source, .. } =
            cause.downcast_ref::<codex_app_server_client::TypedRequestError>()?
        else {
            return None;
        };
        serde_json::from_value(source.data.clone()?).ok()
    })
}

pub(crate) fn is_active_writer_error(err: &color_eyre::eyre::Report) -> bool {
    err.chain()
        .any(|cause| cause.to_string().contains("already has an active writer"))
}

/// Recognizes a draining server's refusal, using the legacy message only when data is absent.
pub(crate) fn is_server_shutting_down_error(error: &JSONRPCErrorError) -> bool {
    error.code == JSONRPC_INVALID_REQUEST
        && match &error.data {
            Some(data) => {
                data.get("reason").and_then(serde_json::Value::as_str) == Some("serverShuttingDown")
            }
            None => error.message == "Server is draining; retry after reconnecting",
        }
}

pub(crate) fn source_agent_path(source: &SessionSource) -> Option<String> {
    match source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_path, .. }) => {
            agent_path.clone().map(String::from)
        }
        _ => None,
    }
}

/// Uses the server capability when available and preserves compatibility with older servers.
pub(crate) fn thread_blocks_direct_input(thread: &Thread) -> bool {
    thread
        .can_accept_direct_input
        .map(|can_accept| !can_accept)
        .unwrap_or_else(|| source_agent_path(&thread.source).is_some())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TurnPermissionsOverride {
    /// Leave the app-server thread's sticky permission profile unchanged.
    Preserve,
    /// Select a named or built-in profile by id.
    ActiveProfile(ActivePermissionProfile),
    /// Apply a user-selected legacy/custom permission profile.
    LegacySandbox(PermissionProfile),
}

#[derive(Debug, thiserror::Error)]
#[error(
    "the selected permission profile cannot be safely represented by the legacy app-server sandbox policy; select a named or legacy-compatible permission profile"
)]
pub(crate) struct UnsupportedLegacyPermissionProfile;

pub(crate) enum ThreadStartChoices<'a> {
    Launch(&'a StartupLaunchChoices),
    // Directory transitions use resolved permissions and bind any fallback to its provider.
    Session {
        additional_dirs: &'a [PathBuf],
        execution: &'a StartupLaunchChoices,
    },
}

/// The environment choice for a new Cloud thread.
pub(crate) enum CloudThreadStart<'a> {
    Project(Option<&'a std::path::Path>),
    Saved(String),
}

impl CloudThreadStart<'_> {
    pub(super) async fn resolve(self) -> Option<codex_app_server_client::EnvironmentSelection> {
        use codex_app_server_client::EnvironmentSelection;
        match self {
            Self::Saved(id) => Some(EnvironmentSelection::Saved(id)),
            Self::Project(Some(cwd)) => {
                codex_app_server_client::cloud_backend::project_from_local_cwd(cwd)
                    .await
                    .map(EnvironmentSelection::Project)
            }
            Self::Project(None) => None,
        }
    }
}

async fn request_thread_start_in_environment(
    request_handle: &AppServerRequestHandle,
    request_id: RequestId,
    params: ThreadStartParams,
    environment: Option<codex_app_server_client::EnvironmentSelection>,
) -> std::result::Result<(ThreadStartResponse, ThreadHistorySupport, bool), TypedRequestError> {
    match environment {
        Some(environment) => request_handle
            .start_cloud_thread_with_environment(request_id, params, environment)
            .await
            .map(|response| (response, ThreadHistorySupport::Paginated, false)),
        None => {
            request_thread_start_with_history_fallback(request_handle, request_id, params).await
        }
    }
}

impl AppServerSession {
    pub(crate) fn path_convention(&self) -> Option<PathConvention> {
        Platform::from_platform_os(self.request_handle.platform_os()).path_convention()
    }

    /// Platform of the app-server process, not necessarily its executor.
    pub(crate) fn app_server_platform_family(&self) -> Option<&str> {
        self.connection_owner
            .as_ref()
            .and_then(AppServerClient::platform_family)
    }

    pub(crate) fn app_server_platform_os(&self) -> Option<&str> {
        self.connection_owner
            .as_ref()
            .and_then(AppServerClient::platform_os)
    }

    pub(crate) fn new(
        backend_id: crate::backend_id::BackendId,
        client: AppServerClient,
        thread_params_mode: ThreadParamsMode,
    ) -> Self {
        let request_handle = client.request_handle();
        Self::from_parts(backend_id, Some(client), request_handle, thread_params_mode)
    }

    fn from_parts(
        backend_id: crate::backend_id::BackendId,
        connection_owner: Option<AppServerClient>,
        request_handle: AppServerRequestHandle,
        thread_params_mode: ThreadParamsMode,
    ) -> Self {
        Self {
            backend_id,
            connection_owner,
            network_policy: None,
            request_handle,
            #[cfg(all(test, windows))]
            disable_local_desktop: false,
            request_id_namespace: None,
            next_request_id: 1,
            automatic_name_writes: HashMap::new(),
            cloud_layout_slots: Arc::new(Semaphore::new(/*permits*/ 4)),
            resume_locks: Arc::default(),
            background_resumes: Arc::default(),
            folder_reads: Arc::new(Semaphore::new(/*permits*/ 8)),
            side_chat_fork_names: HashMap::new(),
            pending_side_skills_refresh: None,
            preparing_saved_chat: false,
            attachment_subscribed: None,
            attachment_resume_lock: None,
            history_pagination: HashMap::new(),
            focused_conversation: None,
            attempted_revision: None,
            frozen_receipt: None,
            unread_revisions: HashMap::new(),
            task_tool_threads: HashSet::new(),
            task_tool_capabilities_dir: None,
            task_search: crate::task_mentions::TaskSearch::default(),
            remote_cwd_override: None,
            thread_params_mode,
            model_provider_override: None,
            history_support: ThreadHistorySupport::Paginated,
            thread_settings_update_supported: true,
            cloud_turn_settings: Default::default(),
            chatgpt_identity: None,
            catalogs: Default::default(),
            server_service_tiers: Default::default(),
            catalog_override: None,
            prefetched_model_list: None,
            daybreak_api_key_compat: Arc::new(tokio::sync::Semaphore::new(/*permits*/ 1)),
            managed_new_thread_defaults: None,
            model_upgrades_blocked: false,
            save_pinned: false,
            external_agent_config_import_id: Mutex::default(),
            dynamic_tool_mcp: None,
        }
    }

    pub(crate) fn attachment_view(&self, id: ThreadId) -> Self {
        let mut view = self
            .request_view()
            .with_thread_tool_transport(self.thread_tool_transport());
        view.attachment_subscribed = Some(false);
        view.attachment_resume_lock = Some(self.resume_locks.for_thread(id));
        view.task_tool_capabilities_dir = self.task_tool_capabilities_dir.clone();
        if self.task_tool_threads.contains(&id) {
            view.task_tool_threads.insert(id);
        }
        if let Some(page) = self.history_pagination.get(&id) {
            view.history_pagination.insert(id, page.clone());
        }
        view
    }

    pub(crate) fn take_attachment_metadata(&mut self, id: ThreadId) -> AttachmentMetadata {
        AttachmentMetadata {
            _resume_lock: self.attachment_resume_lock.take(),
            pagination: self.history_pagination.remove(&id),
            unread_revision: self.unread_revisions.remove(&id),
            history_support: self.history_support,
            task_tools: self.task_tools_available(id),
            side_chat_fork_name: self.side_chat_fork_names.remove(&id),
            subscribed: self.attachment_subscribed == Some(true),
        }
    }

    pub(crate) fn install_attachment_metadata(
        &mut self,
        id: ThreadId,
        metadata: AttachmentMetadata,
        observed_receipt: bool,
    ) {
        if let Some(page) = metadata.pagination {
            self.history_pagination.insert(id, page);
        } else {
            self.history_pagination.remove(&id);
        }
        if metadata.history_support == ThreadHistorySupport::LegacyOnly {
            self.history_support = ThreadHistorySupport::LegacyOnly;
        }
        if metadata.task_tools {
            self.remember_task_tool_thread(id);
        }
        if let Some(name) = metadata.side_chat_fork_name {
            self.side_chat_fork_names.insert(id, name);
        }
        if !observed_receipt {
            self.unread_revisions.remove(&id);
            if let Some(revision) = metadata.unread_revision {
                self.unread_revisions.insert(id, revision);
            }
        }
    }

    pub(crate) fn backend_id(&self) -> crate::backend_id::BackendId {
        self.backend_id
    }

    /// Creates a request-only view without transferring the live connection's events.
    pub(crate) fn request_view(&self) -> Self {
        let mut view = Self::from_parts(
            self.backend_id,
            /*connection_owner*/ None,
            self.request_handle(),
            self.thread_params_mode,
        );
        #[cfg(all(test, windows))]
        {
            view.disable_local_desktop = self.disable_local_desktop;
        }
        view.request_id_namespace = Some(Uuid::new_v4());
        view.cloud_layout_slots = Arc::clone(&self.cloud_layout_slots);
        view.resume_locks = Arc::clone(&self.resume_locks);
        view.background_resumes = Arc::clone(&self.background_resumes);
        view.folder_reads = self.folder_reads.clone();
        view.remote_cwd_override = self.remote_cwd_override.clone();
        view.model_provider_override = self.model_provider_override.clone();
        view.history_support = self.history_support;
        view.thread_settings_update_supported = self.thread_settings_update_supported;
        view.catalogs = self.catalogs.clone();
        view.server_service_tiers = self.server_service_tiers;
        view.catalog_override.clone_from(&self.catalog_override);
        view
    }

    pub(crate) fn task_tool_sender(&self, mut tx: AppEventSender) -> AppEventSender {
        tx.background_resumes = Arc::clone(&self.background_resumes);
        tx.supports_model_provider_selector =
            matches!(self.request_handle, AppServerRequestHandle::InProcess(_))
                || models::supports_model_provider_selector(self.server_version());
        tx
    }

    pub(crate) async fn start_dynamic_tool_mcp(
        &mut self,
        config: Config,
        source_config: crate::worktree_startup::WorktreeSourceConfig,
        workspace_enabled: bool,
        app_event_tx: AppEventSender,
        status_updates: tokio::sync::broadcast::Sender<ThreadStatusChangedNotification>,
    ) -> std::io::Result<()> {
        if self.thread_params_mode == ThreadParamsMode::Cloud {
            return Ok(());
        }
        let worktrees = if !self.uses_remote_workspace() && !config.active_project.is_untrusted() {
            // Listing a fresh, nonexistent thread is read-only and returns an empty page
            // on supported stores. Probe before advertising tools or allocating a checkout.
            let support = self
                .request_handle()
                .request_typed::<codex_app_server_protocol::ThreadAttachmentListResponse>(
                    ClientRequest::ThreadAttachmentList {
                        request_id: RequestId::String(uuid::Uuid::new_v4().to_string()),
                        params: codex_app_server_protocol::ThreadAttachmentListParams {
                            thread_id: uuid::Uuid::new_v4().to_string(),
                            cursor: None,
                            limit: Some(1),
                        },
                    },
                )
                .await;
            match support {
                Err(error) => {
                    tracing::warn!(%error, "managed worktree attachment storage unavailable");
                    None
                }
                Ok(_) => {
                    match crate::managed_worktree_tools::ManagedWorktreeTools::new(
                        &config,
                        source_config,
                    )
                    .await
                    {
                        Ok(service) => Some(service),
                        Err(error) => {
                            tracing::warn!(%error, "managed worktree tools unavailable");
                            None
                        }
                    }
                }
            }
        } else {
            None
        };
        let mut thread_start_params = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, self.thread_params_mode()),
            &config,
            self.thread_params_mode(),
            self.remote_cwd_override(),
            /*session_start_source*/ None,
        );
        let daybreak_launch_override = config
            .config_layer_stack
            .layers_high_to_low()
            .find(|layer| layer.config.get("daybreak").is_some())
            .is_some_and(|layer| {
                matches!(
                    layer.name,
                    codex_config::ConfigLayerSource::SessionFlags
                        | codex_config::ConfigLayerSource::User {
                            profile: Some(_),
                            ..
                        }
                )
            });
        thread_start_params.daybreak_enabled =
            daybreak_launch_override.then_some(config.daybreak_enabled);
        let sidebar_backend = (workspace_enabled
            && !self.uses_remote_workspace()
            && self.supports_document_previews())
        .then_some(self.backend_id());
        let server = Arc::new(
            DynamicToolMcpServer::start(
                self.request_handle(),
                thread_start_params,
                config.features.get().clone(),
                self.task_tool_sender(app_event_tx),
                status_updates,
                worktrees,
                sidebar_backend,
            )
            .await?,
        );
        ThreadToolTransport::Mcp(Arc::clone(&server))
            .check_namespace(&self.request_handle, &config.cwd)
            .await?;
        self.dynamic_tool_mcp = Some(server);
        Ok(())
    }

    pub(crate) fn thread_tool_transport(&self) -> ThreadToolTransport {
        if let Some(server) = self.dynamic_tool_mcp.as_ref() {
            ThreadToolTransport::Mcp(Arc::clone(server))
        } else {
            ThreadToolTransport::Dynamic
        }
    }

    pub(crate) fn with_thread_tool_transport(mut self, transport: ThreadToolTransport) -> Self {
        if let ThreadToolTransport::Mcp(server) = transport {
            self.dynamic_tool_mcp = Some(server);
        }
        self
    }

    pub(crate) fn with_remote_cwd_override(mut self, remote_cwd_override: Option<PathBuf>) -> Self {
        self.remote_cwd_override = remote_cwd_override;
        self
    }

    pub(crate) fn remote_cwd_override(&self) -> Option<&std::path::Path> {
        self.remote_cwd_override.as_deref()
    }

    pub(crate) fn uses_remote_workspace(&self) -> bool {
        matches!(
            self.thread_params_mode,
            ThreadParamsMode::Remote | ThreadParamsMode::Cloud
        )
    }

    pub(crate) fn uses_embedded_app_server(&self) -> bool {
        matches!(&self.request_handle, AppServerRequestHandle::InProcess(_))
    }

    pub(crate) async fn live_thread_permissions(
        &self,
        source: ThreadId,
    ) -> Result<Option<codex_app_server_client::ThreadPermissions>> {
        match &self.connection_owner {
            Some(AppServerClient::InProcess(client)) => {
                Ok(Some(client.thread_permissions(source).await?))
            }
            _ => Ok(None),
        }
    }

    /// Carry capabilities that may exist only in memory when the optional cache is unwritable.
    pub(crate) fn inherit_task_tool_capabilities(&mut self, previous: &Self) {
        self.task_tool_threads.extend(&previous.task_tool_threads);
    }

    pub(crate) fn task_tools_available(&self, thread_id: ThreadId) -> bool {
        self.task_tool_threads.contains(&thread_id)
            || self
                .task_tool_capabilities_dir
                .as_ref()
                .is_some_and(|directory| directory.join(thread_id.to_string()).is_file())
    }

    pub(crate) fn remember_task_tool_thread(&mut self, thread_id: ThreadId) {
        if self.task_tool_threads.insert(thread_id)
            && let Some(directory) = &self.task_tool_capabilities_dir
            && let Err(error) = std::fs::create_dir_all(directory)
                .and_then(|()| std::fs::write(directory.join(thread_id.to_string()), []))
        {
            tracing::warn!(%error, %thread_id, "failed to persist task-reference capability");
        }
    }

    pub(crate) fn codex_home_path(
        &self,
        local_codex_home: &AbsolutePathBuf,
    ) -> Option<AppServerPath> {
        self.connection_owner
            .as_ref()
            .and_then(|client| client.codex_home(local_codex_home))
    }

    pub(crate) fn server_version(&self) -> Option<&str> {
        let Some(AppServerClient::Remote(client)) = &self.connection_owner else {
            return None;
        };
        client.server_version()
    }

    pub(crate) fn server_codex_home(&self) -> Option<&str> {
        let Some(AppServerClient::Remote(client)) = &self.connection_owner else {
            return None;
        };
        client.codex_home()
    }

    // Unlike the in-process server, a local daemon has no launch-specific defaults.
    fn has_daemon_provider_override(&self) -> bool {
        self.thread_params_mode == ThreadParamsMode::Embedded
            && matches!(self.request_handle, AppServerRequestHandle::Remote(_))
            && self.model_provider_override.is_some()
    }

    pub(crate) async fn read_startup_account(
        &mut self,
        config: &Config,
    ) -> Result<GetAccountResponse> {
        // account/read describes the daemon default. An unauthenticated OSS
        // provider must not inherit its credentials or login failures.
        if self.has_daemon_provider_override()
            && !config.model_provider.requires_openai_auth
            && crate::daemon_startup::is_builtin_oss_provider(&config.model_provider_id)
        {
            return Ok(GetAccountResponse {
                account: None,
                user_id: None,
                requires_openai_auth: false,
                workspace_routing: None,
            });
        }
        self.read_account().await
    }

    pub(crate) fn prefetch_model_list(&mut self, config: &Config) {
        let (request, models) = self.request_model_list(config).remote_handle();
        tokio::spawn(request);
        self.prefetched_model_list = Some(models);
    }

    fn request_model_list(
        &mut self,
        config: &Config,
    ) -> impl Future<Output = Result<models::StartupModels>> + use<> {
        let mode = self.thread_params_mode;
        let handle = self.request_handle();
        let request_id = self.next_request_id();
        let server_version = self.server_version().map(str::to_owned);
        let provider = self
            .has_daemon_provider_override()
            .then(|| config.model_provider_id.clone());
        // A later config/read can point the same provider ID at another endpoint.
        let local = self.uses_embedded_app_server().then(|| {
            let id = config.model_provider_id.clone();
            let definition = config.model_providers.get(&id).cloned();
            (id, definition)
        });
        let cwd = config.cwd.clone();
        async move {
            let mut catalog = models::startup_list(
                mode,
                handle,
                request_id,
                server_version.as_deref(),
                provider,
                &cwd,
            )
            .await
            .map_err(|err| {
                bootstrap_request_error("model/list failed during TUI bootstrap", err)
            })?;
            if let Some((id, definition)) = local {
                catalog.provider = Some(id);
                catalog.definition = definition;
            }
            Ok(catalog)
        }
    }

    pub(crate) async fn bootstrap(&mut self, config: &Config) -> Result<AppServerBootstrap> {
        let started_at = Instant::now();
        let account = self.read_startup_account(config).await?;
        let mut bootstrap = self.bootstrap_with_account(config, account).await?;
        bootstrap.duration = started_at.elapsed();
        Ok(bootstrap)
    }

    pub(crate) async fn bootstrap_for_new_thread(
        &mut self,
        config: &Config,
    ) -> Result<AppServerBootstrap> {
        let started_at = Instant::now();
        let account = self.read_startup_account(config).await?;
        let mut bootstrap = self
            .bootstrap_with_account_inner(config, account, EmptyCatalogFallback::ManagedNewThread)
            .await?;
        bootstrap.duration = started_at.elapsed();
        Ok(bootstrap)
    }

    /// Bootstraps using a previously read account.
    ///
    /// Callers must discard a prefetched account after authentication, server, or provider changes.
    pub(crate) async fn bootstrap_with_account(
        &mut self,
        config: &Config,
        account: GetAccountResponse,
    ) -> Result<AppServerBootstrap> {
        self.bootstrap_with_account_inner(config, account, EmptyCatalogFallback::Error)
            .await
    }

    async fn bootstrap_with_account_inner(
        &mut self,
        config: &Config,
        account: GetAccountResponse,
        fallback: EmptyCatalogFallback,
    ) -> Result<AppServerBootstrap> {
        let started_at = Instant::now();
        let models = match self.prefetched_model_list.take() {
            Some(models) => Either::Left(models),
            None => Either::Right(self.request_model_list(config)),
        };
        let requirements_request_id = self.next_request_id();
        let (startup_models, requirements, collaboration_modes) = tokio::try_join!(
            models,
            async {
                match self
                    .request_handle
                    .request_typed::<ConfigRequirementsReadResponse>(
                        ClientRequest::ConfigRequirementsRead {
                            request_id: requirements_request_id,
                            params: None,
                        },
                    )
                    .await
                {
                    Ok(requirements) => Ok(Some(requirements)),
                    // A native transport may expose resolved thread permissions without
                    // exposing the conventional requirements catalog. Keep that absence
                    // distinct from an authoritative response with no requirements.
                    Err(TypedRequestError::Server { source, .. })
                        if self.thread_params_mode == ThreadParamsMode::Cloud
                            && source.code == -32601 =>
                    {
                        Ok(None)
                    }
                    Err(error) => Err(bootstrap_request_error(
                        "configRequirements/read failed during TUI bootstrap",
                        error,
                    )),
                }
            },
            async { Ok(crate::collaboration_modes::list(self.request_handle()).await) },
        )?;
        let catalog_provider = startup_models.provider;
        let mut available_models = startup_models.models;
        let server_service_tiers = requirements
            .as_ref()
            .map(service_tier_resolution::ServerServiceTiers::from_requirements)
            .unwrap_or_default();
        server_service_tiers.constrain(&mut available_models);
        if matches!(account.account, Some(Account::ApiKey {}))
            || config
                .model_providers
                .get(
                    catalog_provider
                        .as_deref()
                        .unwrap_or(&config.model_provider_id),
                )
                .is_some_and(codex_model_provider_info::ModelProviderInfo::has_command_auth)
        {
            available_models = self
                .constrain_api_key_models(
                    config,
                    /*thread_id*/ None,
                    requirements
                        .as_ref()
                        .and_then(|response| response.requirements.as_ref()),
                    available_models,
                )
                .await;
        }
        let requirements = requirements.and_then(|response| response.requirements);
        let allowed_approval_policies = requirements
            .as_ref()
            .and_then(|requirements| requirements.allowed_approval_policies.clone());
        let required_statusline_enabled = statusline::required(requirements.as_ref());
        use crate::app::ModelWelcome as Launch;
        self.model_upgrades_blocked = requirements.as_ref().is_some_and(Launch::protected);
        let daemon = !self.uses_remote_workspace() && !self.uses_embedded_app_server();
        let eligible = matches!(account.account, Some(Account::Chatgpt { .. }))
            && available_models.iter().any(|m| m.model == Launch::TARGET);
        self.model_upgrades_blocked |= daemon && !eligible;
        if daemon && !self.model_upgrades_blocked {
            use crate::config_update::read_effective_config_if_supported as read;
            let config = Box::pin(read(self.request_handle(), &config.codex_home));
            let result = tokio::time::timeout(Duration::from_secs(/*secs*/ 2), config).await;
            let cfg = result.ok().and_then(Result::ok).flatten();
            self.model_upgrades_blocked |= !cfg.as_ref().is_some_and(Launch::can_promote);
            let layers = cfg.and_then(|c| c.layers).unwrap_or_default();
            self.save_pinned = layers.iter().any(|l| {
                let has = |k: &str| l["config"].get(k).is_some();
                l["name"]["type"] == "sessionFlags" && (has("daybreak") || has("service_tier"))
            });
        }
        self.managed_new_thread_defaults = requirements
            .and_then(|requirements| requirements.models)
            .and_then(|models| models.new_thread);
        let default_model = (self.thread_params_mode.settings_owner()
            == ThreadSettingsOwner::Client)
            .then(|| config.model.clone())
            .flatten()
            .or_else(|| {
                available_models
                    .iter()
                    .find(|model| model.is_default)
                    .map(|model| model.model.clone())
            })
            .or_else(|| available_models.first().map(|model| model.model.clone()))
            .or_else(|| match fallback {
                EmptyCatalogFallback::Error => None,
                EmptyCatalogFallback::ManagedNewThread => self
                    .managed_new_thread_defaults
                    .as_ref()
                    .and_then(|defaults| defaults.model.clone()),
            });
        if default_model.is_none() && self.thread_params_mode != ThreadParamsMode::Cloud {
            color_eyre::eyre::bail!(
                "No models are available. Set `model` explicitly or check your model catalog configuration."
            );
        }
        self.catalogs = crate::model_catalog::ProviderCatalogs::new(
            catalog_provider.clone(),
            available_models.clone(),
            startup_models.definition.as_ref(),
        );
        self.server_service_tiers = server_service_tiers;
        self.catalog_override = config.model_catalog.clone().map(Arc::new);

        self.chatgpt_identity = chatgpt_identity(&account);
        let account = SessionAccount::from(account);
        Ok(AppServerBootstrap {
            duration: started_at.elapsed(),
            account_email: account.email().map(str::to_owned),
            auth_mode: account.auth_mode(),
            feedback_audience: account.feedback_audience(),
            has_chatgpt_account: account.has_chatgpt_account(),
            status_account_display: account.display,
            plan_type: account.plan,
            requires_openai_auth: account.requires_openai_auth,
            default_model,
            catalog_provider,
            available_models,
            collaboration_modes,
            allowed_approval_policies,
            required_statusline_enabled,
        })
    }

    pub(crate) fn managed_new_thread_defaults(&self) -> Option<&NewThreadModelDefaults> {
        self.managed_new_thread_defaults.as_ref()
    }

    pub(crate) fn supports_paginated_history(&self) -> bool {
        self.history_support == ThreadHistorySupport::Paginated
    }

    /// Fetches the current account info without refreshing the auth token.
    ///
    /// Used by both `bootstrap` (to populate the initial UI) and `get_login_status`
    /// (to check auth mode without the overhead of a full bootstrap).
    pub(crate) async fn read_account(&mut self) -> Result<GetAccountResponse> {
        let request_id = self.next_request_id();
        account::read_account(&self.request_handle, request_id)
            .await
            .map_err(|err| bootstrap_request_error("account/read failed", err))
    }

    pub(crate) async fn next_event(&mut self) -> Option<AppServerSessionEvent> {
        use codex_app_server_protocol::AccountUpdateReason;
        let event = loop {
            let event = self.connection_owner.as_mut()?.next_event().await;
            if matches!(event, None | Some(AppServerEvent::Disconnected { .. }))
                && let Some(network) = &self.network_policy
            {
                network.policy().invalidate();
            }
            let mut event = event?;
            if let AppServerEvent::ServerNotification(notification) = &mut event
                && let ServerNotification::AgentMessageDelta(delta) = notification.as_mut()
            {
                // Replay only counts text bytes. Discard UI patches before buffering.
                delta.delta_encoded = None;
                if delta.delta.is_empty() {
                    // Keep reading. Returning None would signal a disconnect.
                    continue;
                }
            }
            break event;
        };
        if let codex_app_server_client::AppServerEvent::ServerNotification(notification) = &event {
            match notification.as_ref() {
                codex_app_server_protocol::ServerNotification::AccountUpdated(update) => {
                    if let Some(network) = &self.network_policy {
                        if update.reason != Some(AccountUpdateReason::WorkspaceRoutingReady) {
                            network.policy().invalidate();
                        }
                        tokio::spawn(network.refresh(self.request_handle()));
                    }
                    self.chatgpt_identity = None;
                    self.catalogs.clear();
                }
                codex_app_server_protocol::ServerNotification::ThreadReadStateChanged(change) => {
                    if let Ok(id) = ThreadId::from_string(&change.thread_id) {
                        self.remember_read_state(id, Some(change.read_state.clone()));
                    }
                }
                codex_app_server_protocol::ServerNotification::ThreadNameUpdated(change) => {
                    if let Ok(id) = ThreadId::from_string(&change.thread_id) {
                        self.side_chat_fork_names.remove(&id);
                        if let Some(gate) = self.automatic_name_writes.remove(&id) {
                            gate.close();
                        }
                    }
                }
                _ => {}
            }
        }
        Some(AppServerSessionEvent {
            backend_id: self.backend_id,
            event,
        })
    }

    #[cfg(test)]
    pub(crate) async fn start_thread(&mut self, config: &Config) -> Result<AppServerStartedThread> {
        let mut execution = StartupLaunchChoices::default();
        execution.persistent_available = self.persistent_available_for_new_chat(
            config,
            &config.model_provider_id,
            config.model.as_deref(),
        );
        self.start_thread_in_directory(
            &crate::test_support::client_settings(config),
            config,
            /*selected_profile*/ None,
            &[],
            &execution,
        )
        .await
    }

    pub(crate) async fn start_thread_in_directory(
        &mut self,
        local_settings: &LocalSettings,
        config: &Config,
        selected_profile: Option<&PermissionProfileSelection>,
        additional_dirs: &[PathBuf],
        execution: &StartupLaunchChoices,
    ) -> Result<AppServerStartedThread> {
        let (mut started, _) = self
            .start_thread_with_environment(
                crate::session_start::SessionStartConfig {
                    local_settings,
                    config,
                },
                ThreadStartChoices::Session {
                    additional_dirs,
                    execution,
                },
                /*session_start_source*/ None,
                /*remote_cwd_override*/ None,
                selected_profile,
                CloudThreadStart::Project(None),
            )
            .await?;
        // Embedded directory changes still validate their scoped policy separately.
        if self.thread_params_mode() == ThreadParamsMode::Embedded && selected_profile.is_none() {
            let profile = config.permissions.effective_permission_profile();
            if profile != PermissionProfile::Disabled {
                started.session.permission_profile = profile;
            }
        }
        Ok(started)
    }

    /// Keep the server's task metadata available before the thread/started notification arrives.
    pub(crate) async fn start_thread_with_environment(
        &mut self,
        settings: crate::session_start::SessionStartConfig<'_>,
        choices: ThreadStartChoices<'_>,
        session_start_source: Option<ThreadStartSource>,
        remote_cwd_override: Option<&std::path::Path>,
        selected_profile: Option<&PermissionProfileSelection>,
        cloud_start: CloudThreadStart<'_>,
    ) -> Result<(AppServerStartedThread, Box<Thread>)> {
        if self.thread_params_mode.settings_owner() == ThreadSettingsOwner::Server
            && selected_profile.is_some()
        {
            color_eyre::eyre::bail!(
                "Cloud conversations currently use server-selected permissions."
            );
        }
        let request_id = self.next_request_id();
        let crate::session_start::SessionStartConfig {
            local_settings,
            config,
        } = settings;
        let (choices, additions, execution) = match choices {
            ThreadStartChoices::Launch(choices) => {
                (Some(choices), choices.additional_dirs.as_slice(), choices)
            }
            ThreadStartChoices::Session {
                additional_dirs,
                execution,
            } => (None, additional_dirs, execution),
        };
        let mut launch = match choices {
            Some(choices) => LaunchOverrides::for_launch(
                &config.config_layer_stack,
                config.features.get(),
                self.thread_params_mode(),
                config.bypass_hook_trust,
                choices,
            ),
            None => LaunchOverrides::for_session(config, self.thread_params_mode()),
        };
        if execution.persistent_available {
            launch.disable_goals();
        }
        let defaults_unavailable =
            choices.is_some_and(|choices| choices.server_defaults_unavailable);
        let models = self.models_for_provider(&config.model_provider_id);
        let tier_model = if defaults_unavailable && launch.service_tier.is_none() {
            None
        } else if choices.is_none() || choices.is_some_and(|c| c.server_model_cleared) {
            config.model.as_deref().or_else(|| {
                models
                    .iter()
                    .find(|m| m.is_default)
                    .or(models.first())
                    .map(|m| m.model.as_str())
            })
        } else {
            config.model.as_deref()
        };
        if launch.service_tier != Some(None) {
            launch.service_tier = self.request_service_tier(
                launch
                    .service_tier
                    .as_ref()
                    .and_then(|tier| tier.as_deref()),
                tier_model,
                config,
                local_settings,
            );
        }
        let mut params = thread_start_params_with_reviewer(
            launch,
            config,
            self.thread_params_mode(),
            remote_cwd_override.or(self.remote_cwd_override.as_deref()),
            session_start_source,
            choices,
        );
        // Visualization text alone would replace any instructions the server couldn't report.
        if defaults_unavailable && config.developer_instructions.is_none() {
            params.developer_instructions = None;
        }
        apply_prewarm_reasoning_summary(&mut params, config, &self.request_handle);
        if self.thread_params_mode.settings_owner() == ThreadSettingsOwner::Client {
            params.model_provider = self
                .model_provider_override
                .clone()
                .or(params.model_provider);
            execution.apply_provider_fallback(&mut params);
            params.daybreak_enabled =
                (config.daybreak_enabled && !config.ephemeral).then_some(true);
        }
        let additions = if self.thread_params_mode == ThreadParamsMode::Embedded {
            additions
        } else {
            &[]
        };
        if let Some(selected_profile) = selected_profile {
            // Carry only deliberate additions into a different server-resolved policy.
            params.runtime_workspace_roots = (!additions.is_empty()).then(|| {
                std::iter::once(config.cwd.clone())
                    .chain(additions.iter().map(|dir| config.cwd.join(dir)))
                    .map(LegacyAppPathString::from)
                    .collect()
            });
            params.permissions = Some(selected_profile.profile_id.clone());
            params.sandbox = None;
            params.approval_policy = selected_profile.approval_policy;
            params.approvals_reviewer = selected_profile.approvals_reviewer.map(Into::into);
            remove_permission_config_overrides(&mut params.config);
        } else if let Some(StartupApprovalPolicy::Projectless(policy)) =
            choices.map(|choices| &choices.approval_policy)
            && let Ok(response) = self
                .request_handle()
                .request_typed::<ConfigRequirementsReadResponse>(
                    ClientRequest::ConfigRequirementsRead {
                        request_id: self.next_request_id(),
                        params: None,
                    },
                )
                .await
            && response
                .requirements
                .and_then(|r| r.allowed_approval_policies)
                .is_none_or(|allowed| allowed.contains(policy))
        {
            params.approval_policy = Some(*policy);
        }
        if self.history_support == ThreadHistorySupport::LegacyOnly {
            params.history_mode = None;
        }
        let caller = if self.thread_params_mode.settings_owner() == ThreadSettingsOwner::Client {
            self.thread_tool_transport()
                .check_namespace(&self.request_handle, &config.cwd)
                .await?;
            self.thread_tool_transport().configure(&mut params)
        } else {
            None
        };
        let request_handle = self.request_handle();
        let environment = if self.thread_params_mode == ThreadParamsMode::Cloud {
            cloud_start.resolve().await
        } else {
            None
        };
        let started =
            request_thread_start_in_environment(&request_handle, request_id, params, environment)
                .await;
        let (response, history_support, task_tools_available) = started.map_err(|err| {
            bootstrap_request_error("thread/start failed during TUI bootstrap", err)
        })?;
        if history_support == ThreadHistorySupport::LegacyOnly {
            self.history_support = ThreadHistorySupport::LegacyOnly;
        }
        let cwd = decode_thread_cwd(&response.cwd, self.path_convention())?;
        let (mut started, thread) = started_thread_from_start_response(
            response,
            local_settings,
            config,
            self.thread_params_mode(),
            cwd,
        )
        .await?;
        if let Err(error) = confirm_added_directories(&started.session, additions) {
            let _ = self.thread_unsubscribe(started.session.thread_id).await;
            return Err(error);
        }
        if let Some(caller) = caller {
            caller.bind(started.session.thread_id);
        }
        started.task_tools_available = task_tools_available;
        if task_tools_available {
            self.remember_task_tool_thread(started.session.thread_id);
        }
        Ok((started, thread))
    }

    #[cfg(test)]
    pub(crate) async fn fork_thread(
        &mut self,
        local_settings: &LocalSettings,
        config: Config,
        thread_id: ThreadId,
    ) -> Result<AppServerStartedThread> {
        self.fork_thread_with_permission_mode(
            local_settings,
            config,
            thread_id,
            ForkPermissionMode::InheritSaved,
        )
        .await
    }

    pub(crate) async fn fork_thread_with_permission_mode(
        &mut self,
        local_settings: &LocalSettings,
        config: Config,
        thread_id: ThreadId,
        permission_mode: ForkPermissionMode,
    ) -> Result<AppServerStartedThread> {
        self.fork_thread_at_with_presentation(
            local_settings,
            config,
            thread_id,
            /*last_turn_id*/ None,
            /*before_turn_id*/ None,
            ForkGoalContinuation::StartIfIdle,
            ForkPresentation::Regular,
            /*selected_profile*/ None,
            permission_mode,
            ForkConfigSource::Local,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "fork position and named permissions are independent"
    )]
    pub(crate) async fn fork_thread_at(
        &mut self,
        local_settings: &LocalSettings,
        config: Config,
        parent_permissions: Option<&ConfirmedPermissions>,
        thread_id: ThreadId,
        last_turn_id: Option<String>,
        before_turn_id: Option<String>,
        goal_continuation: ForkGoalContinuation,
        selected_profile: Option<&PermissionProfileSelection>,
    ) -> Result<AppServerStartedThread> {
        self.fork_thread_at_with_presentation(
            local_settings,
            config,
            thread_id,
            last_turn_id,
            before_turn_id,
            goal_continuation,
            ForkPresentation::Regular,
            selected_profile,
            ForkPermissionMode::InheritSaved,
            ForkConfigSource::Session(parent_permissions),
        )
        .await
    }

    pub(crate) async fn fork_thread_for_directory_change(
        &mut self,
        local_settings: &LocalSettings,
        config: Config,
        thread_id: ThreadId,
        selected_profile: Option<&PermissionProfileSelection>,
    ) -> Result<AppServerStartedThread> {
        let permission_mode = match self.thread_params_mode() {
            ThreadParamsMode::Embedded => ForkPermissionMode::OverrideFromCurrentConfig,
            ThreadParamsMode::Remote | ThreadParamsMode::Cloud => ForkPermissionMode::InheritSaved,
        };
        self.fork_thread_at_with_presentation(
            local_settings,
            config,
            thread_id,
            /*last_turn_id*/ None,
            /*before_turn_id*/ None,
            ForkGoalContinuation::DeferUntilNextTurn,
            ForkPresentation::Regular,
            selected_profile,
            permission_mode,
            ForkConfigSource::Directory,
        )
        .await
    }

    /// Fork and inject the side boundary on a request-only view. The live session
    /// keeps receiving notifications and drawing frames while these RPCs run.
    pub(crate) fn sidebar_fork(
        &self,
        settings: LocalSettings,
        config: Config,
        parent_permissions: Option<ConfirmedPermissions>,
        parent: ThreadId,
        profile: Option<PermissionProfileSelection>,
        preferred_storage: SideChatStorage,
    ) -> impl Future<Output = Result<SidebarFork>> + Send + use<> {
        let mut view = self
            .request_view()
            .with_thread_tool_transport(self.thread_tool_transport());
        if self.task_tools_available(parent) {
            view.remember_task_tool_thread(parent);
        }
        async move {
            let mut storage = SideChatStorage::Temporary;
            if preferred_storage == SideChatStorage::Attached
                && view.attached_side_chat_query(parent).await?.is_some()
                && {
                    let thread = view.thread_read(parent, /*include_turns*/ false).await?;
                    !thread.ephemeral && thread.history_mode == ThreadHistoryMode::Paginated
                }
            {
                storage = SideChatStorage::Attached;
            }
            let fork = view
                .fork_side_thread(
                    &settings,
                    config.clone(),
                    parent_permissions.as_ref(),
                    parent,
                    profile.as_ref(),
                    storage,
                )
                .await;
            let thread = match fork {
                Err(err)
                    if storage == SideChatStorage::Attached
                        && side_chat_history::is_attached_thread_store_unsupported(&err) =>
                {
                    storage = SideChatStorage::Temporary;
                    view.fork_side_thread(
                        &settings,
                        config,
                        parent_permissions.as_ref(),
                        parent,
                        profile.as_ref(),
                        storage,
                    )
                    .await?
                }
                result => result?,
            };
            let child = thread.session.thread_id;
            let items = storage.policy().fork_items();
            let boundary = match view.thread_inject_items(child, items).await {
                Ok(_) if storage == SideChatStorage::Attached => {
                    match side_context_checkpoint(thread.session.rollout_path.as_deref()).await {
                        Ok(Some(_)) => Ok(()),
                        Ok(None) => Err("Side conversation context was not saved".to_string()),
                        Err(err) => Err(err.to_string()),
                    }
                }
                result => result.map(|_| ()).map_err(|err| err.to_string()),
            };
            if let Err(message) = &boundary
                && storage == SideChatStorage::Attached
            {
                if let Err(error) = view.thread_delete(child).await {
                    tracing::warn!(%child, %error, "failed to roll back attached side chat");
                } else {
                    color_eyre::eyre::bail!(
                        "Failed to prepare side conversation {child}: {message}"
                    );
                }
            }
            Ok(SidebarFork {
                thread,
                boundary,
                inherited_profile: profile.is_some(),
                storage,
                legacy: view.history_support == ThreadHistorySupport::LegacyOnly,
            })
        }
    }

    pub(crate) fn observe_sidebar_fork(&mut self, fork: &mut SidebarFork) {
        if fork.storage == SideChatStorage::Attached && fork.boundary.is_ok() {
            let child = &mut fork.thread.session;
            self.side_chat_fork_names
                .insert(child.thread_id, child.thread_name.take());
        }
        if fork.legacy {
            self.history_support = ThreadHistorySupport::LegacyOnly;
        }
        if fork.thread.task_tools_available {
            self.remember_task_tool_thread(fork.thread.session.thread_id);
        }
    }

    pub(crate) async fn fork_side_thread(
        &mut self,
        local_settings: &LocalSettings,
        mut config: Config,
        parent_permissions: Option<&ConfirmedPermissions>,
        thread_id: ThreadId,
        selected_profile: Option<&PermissionProfileSelection>,
        storage: SideChatStorage,
    ) -> Result<AppServerStartedThread> {
        storage.configure_fork(&mut config);
        self.fork_thread_at_with_presentation(
            local_settings,
            config,
            thread_id,
            /*last_turn_id*/ None,
            /*before_turn_id*/ None,
            ForkGoalContinuation::StartIfIdle,
            ForkPresentation::SideConversation(storage),
            selected_profile,
            ForkPermissionMode::InheritSaved,
            ForkConfigSource::Session(parent_permissions),
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "keep local preferences separate while the legacy Config parameter is still required"
    )]
    async fn fork_thread_at_with_presentation(
        &mut self,
        local_settings: &LocalSettings,
        config: Config,
        thread_id: ThreadId,
        last_turn_id: Option<String>,
        before_turn_id: Option<String>,
        goal_continuation: ForkGoalContinuation,
        presentation: ForkPresentation,
        selected_profile: Option<&PermissionProfileSelection>,
        permission_mode: ForkPermissionMode,
        config_source: ForkConfigSource<'_>,
    ) -> Result<AppServerStartedThread> {
        if self.thread_params_mode == ThreadParamsMode::Cloud {
            color_eyre::eyre::ensure!(
                presentation == ForkPresentation::Regular,
                "Cloud side chats are unavailable."
            );
            color_eyre::eyre::ensure!(
                before_turn_id.is_none()
                    && goal_continuation == ForkGoalContinuation::StartIfIdle
                    && (permission_mode == ForkPermissionMode::InheritSaved
                        || permission_mode == ForkPermissionMode::Launch(Default::default())),
                "Cloud does not support this fork position or configuration."
            );
            return Box::pin(self.fork_cloud_thread(
                local_settings,
                config,
                thread_id,
                last_turn_id,
            ))
            .await;
        }
        self.thread_tool_transport()
            .check_namespace(&self.request_handle, &config.cwd)
            .await?;
        let fork_parent = match presentation {
            ForkPresentation::Regular => self
                .thread_read(thread_id, /*include_turns*/ false)
                .await
                .ok(),
            ForkPresentation::SideConversation(_) => None,
        };
        let exclude_turns = self.history_support == ThreadHistorySupport::Paginated
            && (fork_parent
                .as_ref()
                .is_some_and(|thread| thread.history_mode == ThreadHistoryMode::Paginated)
                || presentation != ForkPresentation::Regular);
        let request_id = self.next_request_id();
        let mut launch = LaunchOverrides::for_session(&config, self.thread_params_mode());
        let tier = match config_source {
            ForkConfigSource::Local => launch_overrides::launch_tier(&config.config_layer_stack),
            ForkConfigSource::Directory | ForkConfigSource::Session(_) => {
                config.service_tier.clone()
            }
        };
        // CLI forks have no destination tier yet. A model choice alone must not
        // replace the destination's configured tier with a catalog default.
        let tier_model = match config_source {
            ForkConfigSource::Local if tier.is_none() => None,
            _ => launch.model.as_deref(),
        };
        launch.service_tier =
            self.request_service_tier(tier.as_deref(), tier_model, &config, local_settings);
        let mut params = ThreadForkParams {
            attach_to_source: presentation
                == ForkPresentation::SideConversation(SideChatStorage::Attached),
            last_turn_id,
            before_turn_id,
            defer_goal_continuation: goal_continuation == ForkGoalContinuation::DeferUntilNextTurn,
            exclude_turns,
            ..thread_fork_params_from_config(
                launch,
                config.clone(),
                thread_id,
                self.thread_params_mode(),
                self.remote_cwd_override.as_deref(),
            )
        };
        if let ForkConfigSource::Session(parent) = config_source {
            // The response includes the direct parent, but not its ancestors' rules.
            if let Some(flags) = &params.config
                && (flags.contains_key("network")
                    || flags.get("permissions").is_some_and(|rules| {
                        let Some(active) = parent.and_then(|p| p.active.as_ref()) else {
                            return true;
                        };
                        let selected = &rules[&active.id];
                        ["network", "filesystem", "workspace_roots"]
                            .iter()
                            .any(|key| selected.get(*key).is_some())
                            || matches!(&active.extends, Some(base) if !base.starts_with(':'))
                    }))
            {
                color_eyre::eyre::bail!("Cannot verify custom launch rules on a saved fork.");
            }
            params.cwd = None;
        }
        if matches!(presentation, ForkPresentation::SideConversation(_)) {
            params.thread_source = Some(ThreadSource::Feature(SIDE_CHAT_SOURCE.to_string()));
        }
        params.model_provider = match config_source {
            ForkConfigSource::Local => self
                .model_provider_override
                .clone()
                .or(params.model_provider),
            ForkConfigSource::Directory | ForkConfigSource::Session(_) => {
                Some(config.model_provider_id.clone())
            }
        };
        // Locked views and CLI forks cannot use local launch roots.
        params.runtime_workspace_roots = match config_source {
            ForkConfigSource::Local
                if matches!(
                    permission_mode,
                    ForkPermissionMode::OverrideFromCurrentConfig | ForkPermissionMode::Worktree(_)
                ) =>
            {
                params.runtime_workspace_roots.take()
            }
            ForkConfigSource::Directory => {
                Some(LegacyAppPathString::from_abs_paths(&config.workspace_roots))
            }
            ForkConfigSource::Session(Some(parent)) => Some(
                parent
                    .roots
                    .iter()
                    .cloned()
                    .map(LegacyAppPathString::from)
                    .collect(),
            ),
            ForkConfigSource::Local | ForkConfigSource::Session(None) => fork_parent
                .as_ref()
                .and_then(|parent| match parent.environments.as_deref()? {
                    [] => Some(Vec::new()),
                    envs => envs
                        .iter()
                        .find(|env| env.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID)
                        .map(|env| env.runtime_workspace_roots.clone()),
                }),
        };
        let mut expected_cwd = None;
        if let ForkPermissionMode::Launch(choices) = &permission_mode {
            let parent = fork_parent
                .as_ref()
                .ok_or_else(|| color_eyre::eyre::eyre!("Cannot verify the fork parent."))?;
            if let Some(cwd) = params.cwd.take() {
                let destination = if self.thread_params_mode() == ThreadParamsMode::Remote {
                    crate::config_update::resolve_remote_cwd(&self.request_handle, cwd).await?
                } else {
                    PathUri::from_abs_path(&config.cwd)
                };
                expected_cwd = Some(crate::config_update::directory_spelling(destination));
                if decode_thread_cwd(&parent.cwd, self.path_convention())
                    .ok()
                    .map(crate::config_update::directory_spelling)
                    != expected_cwd
                {
                    color_eyre::eyre::bail!(
                        "Cannot verify saved permissions when forking into another directory."
                    );
                }
            }
            params.approval_policy = choices.approval_policy.map(Into::into);
            params.approvals_reviewer = choices.approvals_reviewer.map(Into::into);
            params.permissions = choices.profile_id.clone();
            params.sandbox = choices
                .workspace_write
                .as_ref()
                .map(|_| codex_app_server_protocol::SandboxMode::WorkspaceWrite);
            if let Some(overrides) = params.config.as_mut() {
                overrides.remove("default_permissions");
            }
        } else if let ForkPermissionMode::Worktree(reviewer) = permission_mode {
            params.approvals_reviewer = reviewer.map(Into::into);
        } else if permission_mode == ForkPermissionMode::InheritSaved && selected_profile.is_none()
        {
            params.approval_policy = None;
            params.approvals_reviewer = None;
            params.sandbox = None;
            params.permissions = None;
            remove_permission_config_overrides(&mut params.config);
        } else if let Some(selected_profile) = selected_profile {
            params.permissions = Some(selected_profile.profile_id.clone());
            params.sandbox = None;
            params.approval_policy = selected_profile.approval_policy;
            params.approvals_reviewer = selected_profile.approvals_reviewer.map(Into::into);
            remove_permission_config_overrides(&mut params.config);
        }
        let caller = self
            .thread_tool_transport()
            .configure_mcp(&mut params.config, /*thread*/ None);
        let response: ThreadForkResponse = match self
            .request_handle
            .request_typed(ClientRequest::ThreadFork {
                request_id,
                params: params.clone(),
            })
            .await
        {
            Ok(response) => response,
            Err(TypedRequestError::Server { source, .. })
                if params.exclude_turns
                    && !params.attach_to_source
                    && is_history_pagination_unsupported(&source) =>
            {
                self.history_support = ThreadHistorySupport::LegacyOnly;
                params.exclude_turns = false;
                let request_id = self.next_request_id();
                self.request_handle
                    .request_typed(ClientRequest::ThreadFork { request_id, params })
                    .await
                    .map_err(|err| {
                        bootstrap_request_error("thread/fork failed during TUI bootstrap", err)
                    })?
            }
            Err(err) => {
                return Err(bootstrap_request_error(
                    "thread/fork failed during TUI bootstrap",
                    err,
                ));
            }
        };
        let cwd = decode_thread_cwd(&response.cwd, self.path_convention());
        // A pending permission selection never changes the requested directory.
        let mismatch = if let ForkConfigSource::Session(Some(parent)) = config_source {
            let roots = decode_workspace_roots(
                reported_workspace_roots(&response.thread, &response.runtime_workspace_roots),
                /*local_start*/ false,
            );
            cwd.as_ref().ok() != Some(&parent.cwd)
                || roots.as_ref() != Ok(&parent.roots)
                || (selected_profile.is_none()
                    && (response.active_permission_profile.clone().map(Into::into)
                        != parent.active
                        || response.approval_policy != parent.policy
                        || response.approvals_reviewer.to_core() != parent.reviewer
                        || !response
                            .sandbox
                            .permission_profile_for_cwd(&parent.cwd)
                            .is_ok_and(|child| child == parent.profile)))
        } else if let ForkPermissionMode::Launch(choices) = &permission_mode {
            let layers = &config.config_layer_stack;
            let requirements = layers.requirements();
            let managed = layers.requirements_toml();
            let allowed = &managed.allowed_permission_profiles;
            let policy = response.approval_policy.to_core();
            let reviewer = response.approvals_reviewer.to_core();
            let active = response.active_permission_profile.as_ref().map(|p| &p.id);
            let profile = response.sandbox.permission_profile_template();
            let workspace = choices.workspace_write.as_ref();
            // The legacy sandbox also lists the parent’s runtime roots, checked below.
            let mut sandbox = response.sandbox.clone();
            if let codex_app_server_protocol::SandboxPolicy::WorkspaceWrite {
                writable_roots, ..
            } = &mut sandbox
                && let Some([env]) = fork_parent.as_ref().and_then(|p| p.environments.as_deref())
            {
                writable_roots.retain(|root| !env.runtime_workspace_roots.contains(root));
            }
            let auto_review = requirements.auto_review_required_for_model(&response.model);
            // A matching reviewer alone doesn't prevent prefix rules from bypassing review.
            let requires_ignore = managed
                .auto_review
                .as_ref()
                .and_then(|r| r.ignore_rules.as_ref())
                .is_some_and(|models| models.contains(&response.model));
            let missing_rule = requires_ignore
                && !self
                    .request_handle()
                    .request_typed::<ConfigRequirementsReadResponse>(
                        ClientRequest::ConfigRequirementsRead {
                            request_id: self.next_request_id(),
                            params: None,
                        },
                    )
                    .await
                    .ok()
                    .and_then(|r| r.requirements?.auto_review?.ignore_rules)
                    .is_some_and(|models| models.contains(&response.model));
            !profile.is_ok_and(|p| {
                requirements.permission_profile.can_set(&p).is_ok()
                    && !(auto_review && p.file_system_sandbox_policy().has_full_disk_write_access())
            }) || missing_rule
                || requirements.approval_policy.can_set(&policy).is_err()
                || requirements.approvals_reviewer.can_set(&reviewer).is_err()
                || (auto_review
                    && reviewer != codex_protocol::config_types::ApprovalsReviewer::AutoReview)
                || choices.approval_policy.is_some_and(|value| policy != value)
                || choices.approvals_reviewer.is_some_and(|r| r != reviewer)
                || (choices.profile_id.is_some() && choices.profile_id.as_ref() != active)
                || allowed
                    .as_ref()
                    .is_some_and(|ids| active.and_then(|id| ids.get(id)) != Some(&true))
                || workspace.is_some_and(|expected| &sandbox != expected)
        } else {
            false
        };
        // Locked views and CLI forks both rely on thread/read for per-executor roots.
        let changed_environments = (matches!(config_source, ForkConfigSource::Session(None))
            || matches!(permission_mode, ForkPermissionMode::Launch(_)))
            && fork_parent
                .as_ref()
                .and_then(|parent| parent.environments.as_deref())
                .is_some_and(|envs| response.thread.environments.as_deref() != Some(envs));
        let changed_cwd = expected_cwd.is_some()
            && cwd
                .as_ref()
                .ok()
                .cloned()
                .map(crate::config_update::directory_spelling)
                != expected_cwd;
        if mismatch || changed_environments || changed_cwd {
            if let Ok(child) = ThreadId::from_string(&response.thread.id)
                && child != thread_id
            {
                let _ = self.thread_unsubscribe(child).await;
                if presentation == ForkPresentation::SideConversation(SideChatStorage::Attached) {
                    let _ = self.thread_delete(child).await;
                } else {
                    let _ = self.thread_archive(child).await;
                }
            }
            color_eyre::eyre::bail!(
                "The server did not confirm the requested fork permissions or directories."
            );
        }
        let mut response = response;
        if presentation == ForkPresentation::Regular
            && !response.thread.ephemeral
            && let Err(error) = self
                .hydrate_initial_thread_history(
                    &mut response.thread,
                    /*turn_cursor*/ None,
                    /*item_cursor*/ None,
                    Some(&config),
                    Some(local_settings),
                    HistoryHydrationScope::Initial,
                )
                .await
        {
            tracing::warn!(
                thread_id = %response.thread.id,
                error = %error,
                "preserving the created fork after bounded history hydration failed"
            );
        }
        let cwd = cwd?;
        let mut started = started_thread_from_fork_response(response, local_settings, cwd).await?;
        if let Some(caller) = caller {
            caller.bind(started.session.thread_id);
        }
        if presentation != ForkPresentation::Regular {
            started.session.daybreak_enabled = false;
        }
        started.session.fork_parent_title = fork_parent.and_then(|thread| thread.name);
        if self.task_tools_available(thread_id) {
            started.task_tools_available = true;
            self.remember_task_tool_thread(started.session.thread_id);
        }
        Ok(started)
    }

    pub(crate) fn thread_params_mode(&self) -> ThreadParamsMode {
        self.thread_params_mode
    }

    fn request_service_tier(
        &self,
        tier: Option<&str>,
        model: Option<&str>,
        config: &Config,
        local_settings: &LocalSettings,
    ) -> Option<Option<String>> {
        let features = config.features.get();
        if tier == Some(codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE) {
            return Some(tier.map(str::to_owned));
        }
        let opt_out = local_settings.notices.fast_default_opt_out;
        // A fork may use a different provider even when the model slug is identical.
        let models = self.models_for_provider(&config.model_provider_id);
        let model = model.filter(|_| {
            !models.is_empty() && self.catalog_override.as_deref() == config.model_catalog.as_ref()
        });
        match model {
            Some(model) => service_tier_resolution::service_tier_update_for_core(
                tier, opt_out, features, model, &models,
            ),
            None => service_tier_resolution::launch_service_tier(
                tier.map(|tier| Some(tier.to_owned())),
                opt_out,
                features,
            ),
        }
    }

    async fn fork_parent_title_from_app_server(
        &mut self,
        forked_from_id: Option<&str>,
    ) -> Option<String> {
        let forked_from_id = forked_from_id?;
        let forked_from_id = match ThreadId::from_string(forked_from_id) {
            Ok(thread_id) => thread_id,
            Err(err) => {
                tracing::warn!("Failed to parse fork parent thread id from app server: {err}");
                return None;
            }
        };

        match self
            .thread_read(forked_from_id, /*include_turns*/ false)
            .await
        {
            Ok(thread) => thread.name,
            Err(err) => {
                tracing::warn!("Failed to read fork parent metadata from app server: {err}");
                None
            }
        }
    }

    /// Lists thread ids that the app server currently holds in memory.
    ///
    /// Used by `App::backfill_loaded_subagent_threads` to discover subagent threads that were
    /// spawned before the TUI connected. The caller then fetches full metadata per thread via
    /// `thread_read` and walks the spawn tree.
    pub(crate) async fn thread_loaded_list(
        &mut self,
        params: ThreadLoadedListParams,
    ) -> Result<ThreadLoadedListResponse> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadLoadedList { request_id, params })
            .await
            .wrap_err("failed to list loaded threads from app server")
    }

    pub(crate) fn validate_thread_response(thread: &Thread, requested: ThreadId) -> Result<()> {
        let id = ThreadId::from_string(&thread.id)?;
        color_eyre::eyre::ensure!(
            requested == id,
            "server returned a different thread than requested"
        );
        Ok(())
    }

    pub(crate) async fn thread_read(
        &mut self,
        thread_id: ThreadId,
        include_turns: bool,
    ) -> Result<Thread> {
        let request_id = self.next_request_id();
        let response = self
            .request_handle
            .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
                request_id,
                params: ThreadReadParams {
                    thread_id: thread_id.to_string(),
                    include_turns,
                },
            })
            .await;
        let mut response: ThreadReadResponse = match response {
            Ok(response) => {
                Self::validate_thread_response(&response.thread, thread_id)?;
                // Freeze the metadata revision observed before history hydration.
                if !include_turns {
                    self.remember_read_state(thread_id, response.read_state);
                }
                return Ok(response.thread);
            }
            Err(TypedRequestError::Server { source, .. })
                if include_turns
                    && source.message
                        == "paginated threads do not support thread/read(includeTurns=true)" =>
            {
                let request_id = self.next_request_id();
                self.request_handle
                    .request_typed(ClientRequest::ThreadRead {
                        request_id,
                        params: ThreadReadParams {
                            thread_id: thread_id.to_string(),
                            include_turns: false,
                        },
                    })
                    .await
                    .wrap_err("thread/read failed during TUI session lookup")?
            }
            Err(err) => return Err(err).wrap_err("thread/read failed during TUI session lookup"),
        };
        Self::validate_thread_response(&response.thread, thread_id)?;
        self.hydrate_initial_thread_history(
            &mut response.thread,
            /*turn_cursor*/ None,
            /*item_cursor*/ None,
            /*config*/ None,
            /*local_settings*/ None,
            HistoryHydrationScope::Initial,
        )
        .await?;
        Ok(response.thread)
    }

    pub(crate) async fn thread_archive(&mut self, thread_id: ThreadId) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadArchiveResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadArchive {
                request_id,
                params: ThreadArchiveParams {
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("failed to archive session")?;
        Ok(())
    }

    pub(crate) async fn thread_delete(&mut self, thread_id: ThreadId) -> Result<()> {
        self.delete_thread(thread_id, Vec::new()).await
    }

    async fn delete_thread(&mut self, thread_id: ThreadId, side_chats: Vec<String>) -> Result<()> {
        let includes_side_chats = !side_chats.is_empty();
        let request_id = self.next_request_id();
        let result = self
            .request_handle
            .request_typed::<ThreadDeleteResponse>(ClientRequest::ThreadDelete {
                request_id,
                params: ThreadDeleteParams {
                    thread_id: thread_id.to_string(),
                    saved_side_chat_ids: includes_side_chats.then_some(side_chats),
                },
            })
            .await;
        let compatibility_error = includes_side_chats
            && !self.uses_embedded_app_server()
            && matches!(&result, Err(TypedRequestError::Server { source, .. })
                if source.message.ends_with("delete the attached thread first"));
        result.wrap_err(if compatibility_error {
            crate::daemon_startup::FAILURE_HINT
        } else {
            "failed to delete session"
        })?;
        self.side_chat_fork_names.remove(&thread_id);
        Ok(())
    }

    pub(crate) async fn thread_unarchive(&mut self, thread_id: ThreadId) -> Result<Thread> {
        let request_id = self.next_request_id();
        let response: ThreadUnarchiveResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadUnarchive {
                request_id,
                params: ThreadUnarchiveParams {
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("failed to unarchive session")?;
        Ok(response.thread)
    }

    pub(crate) async fn thread_metadata_update_daybreak(
        &mut self,
        thread_id: ThreadId,
        enabled: bool,
    ) -> std::result::Result<ThreadMetadataUpdateResponse, TypedRequestError> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadMetadataUpdate {
                request_id,
                params: ThreadMetadataUpdateParams {
                    thread_id: thread_id.to_string(),
                    project_id: None,
                    daybreak_enabled: Some(enabled),
                    git_info: None,
                },
            })
            .await
    }

    pub(crate) async fn thread_metadata_update_branch(
        &mut self,
        thread_id: ThreadId,
        branch: String,
    ) -> Result<ThreadMetadataUpdateResponse> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadMetadataUpdate {
                request_id,
                params: ThreadMetadataUpdateParams {
                    thread_id: thread_id.to_string(),
                    project_id: None,
                    daybreak_enabled: None,
                    git_info: Some(ThreadMetadataGitInfoUpdateParams {
                        sha: None,
                        branch: Some(Some(branch)),
                        origin_url: None,
                    }),
                },
            })
            .await
            .wrap_err("thread/metadata/update failed while syncing git branch")
    }

    pub(crate) async fn thread_settings_update(
        &mut self,
        params: ThreadSettingsUpdateParams,
    ) -> Result<bool> {
        if !self.thread_settings_update_supported {
            return Ok(false);
        }
        let request_id = self.next_request_id();
        match self
            .request_handle
            .request_typed::<ThreadSettingsUpdateResponse>(ClientRequest::ThreadSettingsUpdate {
                request_id,
                params,
            })
            .await
        {
            Ok(_) => Ok(true),
            Err(TypedRequestError::Server { source, .. })
                if is_method_unsupported(&source, THREAD_SETTINGS_UPDATE_METHOD) =>
            {
                // Older remote app servers can reject this experimental method as
                // method-not-found, experimental-capability-gated, or an unknown
                // request variant. Treat those as a session-level capability
                // downgrade so local TUI setting changes stay best-effort instead
                // of showing an error every time the user changes model, effort, or mode.
                self.thread_settings_update_supported = false;
                Ok(false)
            }
            Err(err) => Err(err).wrap_err("thread/settings/update failed in TUI"),
        }
    }

    pub(crate) async fn thread_inject_items(
        &mut self,
        thread_id: ThreadId,
        items: Vec<ResponseItem>,
    ) -> Result<ThreadInjectItemsResponse> {
        let items = items
            .into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .wrap_err("failed to encode thread/inject_items payload")?;
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadInjectItems {
                request_id,
                params: ThreadInjectItemsParams {
                    thread_id: thread_id.to_string(),
                    items,
                },
            })
            .await
            .wrap_err("thread/inject_items failed during TUI side conversation setup")
    }

    pub(crate) async fn thread_prepare_approved_plan(
        &mut self,
        params: ThreadPrepareApprovedPlanParams,
    ) -> Result<String> {
        let request_id = self.next_request_id();
        let response: ThreadPrepareApprovedPlanResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadPrepareApprovedPlan { request_id, params })
            .await
            .wrap_err("thread/prepareApprovedPlan failed in TUI")?;
        Ok(response.prompt)
    }

    #[allow(clippy::too_many_arguments)]
    async fn turn_start(
        &mut self,
        thread_id: ThreadId,
        turn_trigger: &str,
        client_user_message_id: String,
        items: Vec<UserInput>,
        cwd: PathBuf,
        approval_policy: Option<AskForApproval>,
        approvals_reviewer: Option<codex_app_server_protocol::ApprovalsReviewer>,
        permissions_override: TurnPermissionsOverride,
        model: String,
        effort: Option<codex_protocol::openai_models::ReasoningEffort>,
        summary: Option<codex_protocol::config_types::ReasoningSummary>,
        service_tier: Option<Option<String>>,
        collaboration_mode: Option<codex_protocol::config_types::CollaborationMode>,
        output_schema: Option<serde_json::Value>,
        cyber_access_program: Option<codex_app_server_protocol::CyberAccessProgram>,
        cloud_selection: Option<&user_message_submission::CloudTurnSettings>,
    ) -> Result<TurnStartResponse> {
        let mut params = TurnStartParams {
            thread_id: thread_id.to_string(),
            turn_trigger: Some(turn_trigger.to_string()),
            client_user_message_id: Some(client_user_message_id),
            input: items,
            output_schema,
            cyber_access_program,
            ..TurnStartParams::default()
        };
        if self.thread_params_mode.settings_owner() == ThreadSettingsOwner::Client {
            let (sandbox_policy, permissions) =
                turn_permissions_overrides(permissions_override, cwd.as_path())?;
            // Even an unchanged cwd would reset the thread's selected environments.
            params.approval_policy = approval_policy;
            params.approvals_reviewer = approvals_reviewer;
            params.sandbox_policy = sandbox_policy;
            params.permissions = permissions;
            params.model = Some(model);
            params.service_tier = service_tier;
            params.effort = effort;
            params.summary = summary;
            params.collaboration_mode = collaboration_mode;
        } else if let Some(selection) = cloud_selection {
            selection.apply(&mut params);
        }
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::TurnStart { request_id, params })
            .await
            .wrap_err("turn/start failed in TUI")
    }

    pub(crate) async fn turn_interrupt(
        &mut self,
        thread_id: ThreadId,
        turn_id: String,
    ) -> std::result::Result<(), TypedRequestError> {
        let request_id = self.next_request_id();
        let _: TurnInterruptResponse = self
            .request_handle
            .request_typed(ClientRequest::TurnInterrupt {
                request_id,
                params: TurnInterruptParams {
                    thread_id: thread_id.to_string(),
                    turn_id,
                },
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn startup_interrupt(
        &mut self,
        thread_id: ThreadId,
    ) -> std::result::Result<(), TypedRequestError> {
        self.turn_interrupt(thread_id, String::new()).await
    }

    pub(crate) async fn turn_steer(
        &mut self,
        thread_id: ThreadId,
        turn_id: String,
        client_user_message_id: String,
        items: Vec<UserInput>,
    ) -> std::result::Result<TurnSteerResponse, TypedRequestError> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::TurnSteer {
                request_id,
                params: TurnSteerParams {
                    thread_id: thread_id.to_string(),
                    client_user_message_id: Some(client_user_message_id),
                    input: items,
                    responsesapi_client_metadata: None,
                    responsesapi_client_metadata_patch: None,
                    additional_context: None,
                    expected_turn_id: turn_id,
                },
            })
            .await
    }

    pub(crate) fn automatic_thread_name_writer(
        &mut self,
        thread_id: ThreadId,
        expected_name: Option<String>,
    ) -> AutomaticThreadName {
        self.automatic_name_writes
            .retain(|_, gate| Arc::strong_count(gate) > 1);
        let session = self.request_view();
        let gate = self
            .automatic_name_writes
            .entry(thread_id)
            .or_insert_with(|| Arc::new(Semaphore::new(/*permits*/ 1)));
        AutomaticThreadName {
            session,
            thread_id,
            gate: Arc::clone(gate),
            expected_name,
        }
    }

    /// Retire pending reads and finish any automatic save before the first manual edit.
    pub(crate) fn retire_automatic_name(
        &mut self,
        thread_id: ThreadId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let gate = self.automatic_name_writes.remove(&thread_id)?;
        Some(tokio::spawn(async move {
            let _permit = gate.acquire().await.ok();
            gate.close();
        }))
    }

    pub(crate) async fn thread_set_name(
        &mut self,
        thread_id: ThreadId,
        name: String,
    ) -> Result<()> {
        let gate = self.automatic_name_writes.get(&thread_id).cloned();
        let _permit = match &gate {
            // The UI awaits manual renames. Never hold it up behind a native Cloud RPC.
            Some(gate) if matches!(&self.request_handle, AppServerRequestHandle::Cloud(_)) => {
                Some(gate.try_acquire().wrap_err(
                    "An automatic title is still being saved. Try renaming the thread again.",
                )?)
            }
            Some(gate) => Some(gate.acquire().await?),
            None => None,
        };
        let request_id = self.next_request_id();
        let _: ThreadSetNameResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadSetName {
                request_id,
                params: ThreadSetNameParams {
                    thread_id: thread_id.to_string(),
                    name,
                },
            })
            .await
            .wrap_err("thread/name/set failed in TUI")?;
        self.side_chat_fork_names.remove(&thread_id);
        if let Some(gate) = gate.as_ref() {
            gate.close();
            self.automatic_name_writes.remove(&thread_id);
        }
        Ok(())
    }

    pub(crate) async fn thread_memory_mode_set(
        &mut self,
        thread_id: ThreadId,
        mode: ThreadMemoryMode,
    ) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadMemoryModeSetResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadMemoryModeSet {
                request_id,
                params: ThreadMemoryModeSetParams {
                    thread_id: thread_id.to_string(),
                    mode,
                },
            })
            .await
            .wrap_err("thread/memoryMode/set failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn memory_reset(&mut self) -> Result<()> {
        let request_id = self.next_request_id();
        let _: MemoryResetResponse = self
            .request_handle
            .request_typed(ClientRequest::MemoryReset {
                request_id,
                params: None,
            })
            .await
            .wrap_err("memory/reset failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn thread_goal_get(
        &mut self,
        thread_id: ThreadId,
    ) -> Result<ThreadGoalGetResponse> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadGoalGet {
                request_id,
                params: ThreadGoalGetParams {
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("thread/goal/get failed in TUI")
    }

    pub(crate) async fn thread_goal_set(
        &mut self,
        thread_id: ThreadId,
        objective: Option<String>,
        status: Option<ThreadGoalStatus>,
        token_budget: Option<Option<i64>>,
    ) -> Result<ThreadGoalSetResponse> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadGoalSet {
                request_id,
                params: ThreadGoalSetParams {
                    origin: Some(codex_app_server_protocol::ThreadGoalMutationOrigin::User),
                    thread_id: thread_id.to_string(),
                    objective,
                    status,
                    token_budget,
                },
            })
            .await
            .wrap_err("thread/goal/set failed in TUI")
    }

    pub(crate) async fn thread_goal_clear(
        &mut self,
        thread_id: ThreadId,
    ) -> Result<ThreadGoalClearResponse> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ThreadGoalClear {
                request_id,
                params: ThreadGoalClearParams {
                    origin: Some(codex_app_server_protocol::ThreadGoalMutationOrigin::User),
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("thread/goal/clear failed in TUI")
    }

    pub(crate) async fn logout_account(&mut self) -> Result<()> {
        let request_id = self.next_request_id();
        let _: LogoutAccountResponse = self
            .request_handle
            .request_typed(ClientRequest::LogoutAccount {
                request_id,
                params: None,
            })
            .await
            .wrap_err("account/logout failed in TUI")?;
        Ok(())
    }

    pub(crate) fn blank_unsubscribe(&mut self, id: ThreadId) -> BlankUnsubscribe {
        BlankUnsubscribe(self.thread_unsubscribe(id).boxed())
    }

    pub(crate) fn thread_unsubscribe(
        &mut self,
        thread_id: ThreadId,
    ) -> impl Future<Output = Result<()>> + use<> {
        let request_id = self.next_request_id();
        let handle = self.request_handle();
        async move {
            let _: ThreadUnsubscribeResponse = handle
                .request_typed(ClientRequest::ThreadUnsubscribe {
                    request_id,
                    params: ThreadUnsubscribeParams {
                        thread_id: thread_id.to_string(),
                    },
                })
                .await
                .wrap_err("thread/unsubscribe failed in TUI")?;
            Ok(())
        }
    }

    pub(crate) async fn thread_compact_start(&mut self, thread_id: ThreadId) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadCompactStartResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadCompactStart {
                request_id,
                params: ThreadCompactStartParams {
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("thread/compact/start failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn thread_shell_command(
        &mut self,
        thread_id: ThreadId,
        command: String,
    ) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadShellCommandResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadShellCommand {
                request_id,
                params: ThreadShellCommandParams {
                    thread_id: thread_id.to_string(),
                    command,
                    timeout_ms: None,
                },
            })
            .await
            .wrap_err("thread/shellCommand failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn thread_approve_guardian_denied_action(
        &mut self,
        thread_id: ThreadId,
        event: &GuardianAssessmentEvent,
    ) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadApproveGuardianDeniedActionResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadApproveGuardianDeniedAction {
                request_id,
                params: ThreadApproveGuardianDeniedActionParams {
                    thread_id: thread_id.to_string(),
                    event: serde_json::to_value(event)
                        .wrap_err("failed to serialize Auto Review denial event")?,
                },
            })
            .await
            .wrap_err("thread/approveGuardianDeniedAction failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn list_background_terminals(
        &mut self,
        thread_id: ThreadId,
    ) -> Result<Vec<ThreadBackgroundTerminal>> {
        let mut terminals = Vec::new();
        let mut cursor = None;
        loop {
            let request_id = self.next_request_id();
            let page: ThreadBackgroundTerminalsListResponse = self
                .request_handle
                .request_typed(ClientRequest::ThreadBackgroundTerminalsList {
                    request_id,
                    params: ThreadBackgroundTerminalsListParams {
                        thread_id: thread_id.to_string(),
                        cursor,
                        limit: None,
                    },
                })
                .await?;
            terminals.extend(page.data);
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(terminals);
            }
        }
    }

    pub(crate) async fn thread_background_terminals_clean(
        &mut self,
        thread_id: ThreadId,
    ) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadBackgroundTerminalsCleanResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadBackgroundTerminalsClean {
                request_id,
                params: ThreadBackgroundTerminalsCleanParams {
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("thread/backgroundTerminals/clean failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn review_start(
        &mut self,
        thread_id: ThreadId,
        target: ReviewTarget,
    ) -> Result<ReviewStartResponse> {
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::ReviewStart {
                request_id,
                params: ReviewStartParams {
                    thread_id: thread_id.to_string(),
                    target,
                    delivery: Some(ReviewDelivery::Inline),
                },
            })
            .await
            .wrap_err("review/start failed in TUI")
    }

    pub(crate) async fn skills_list(
        &mut self,
        params: SkillsListParams,
    ) -> Result<SkillsListResponse> {
        self.pending_side_skills_refresh = None;
        let request_id = self.next_request_id();
        self.request_handle
            .request_typed(ClientRequest::SkillsList { request_id, params })
            .await
            .wrap_err("skills/list failed in TUI")
    }

    pub(crate) async fn reload_user_config(&mut self) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ConfigWriteResponse = self
            .request_handle
            .request_typed(ClientRequest::ConfigBatchWrite {
                request_id,
                params: ConfigBatchWriteParams {
                    edits: Vec::new(),
                    file_path: None,
                    expected_version: None,
                    reload_user_config: true,
                },
            })
            .await
            .wrap_err("config/batchWrite failed while reloading user config in TUI")?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn resolve_server_request(
        &self,
        request_id: RequestId,
        result: serde_json::Value,
    ) -> std::io::Result<()> {
        let client = self.connection_owner.as_ref().ok_or_else(|| {
            std::io::Error::other("request-only session cannot resolve server requests")
        })?;
        client.resolve_server_request(request_id, result).await
    }

    pub(crate) async fn shutdown(mut self) -> std::io::Result<()> {
        self.task_search.cancel();
        match self.connection_owner {
            Some(client) => client.shutdown().await,
            None => Ok(()),
        }
    }

    pub(crate) fn request_handle(&self) -> AppServerRequestHandle {
        self.request_handle.clone()
    }

    pub(crate) fn next_request_id(&mut self) -> RequestId {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        self.request_id_namespace.map_or_else(
            || RequestId::Integer(request_id),
            |namespace| RequestId::String(format!("picker-{namespace}-{request_id}")),
        )
    }
}

pub(crate) async fn start_thread_with_request_handle(
    request_handle: AppServerRequestHandle,
    local_settings: &LocalSettings,
    config: Config,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<PathBuf>,
    thread_tool_transport: ThreadToolTransport,
    mut launch_choices: StartupLaunchChoices,
) -> Result<AppServerStartedThread> {
    let environment = launch_choices.cloud_environment.take();
    let request_id = RequestId::String(format!("startup-thread-start-{}", Uuid::new_v4()));
    let mut launch = LaunchOverrides::for_launch(
        &config.config_layer_stack,
        config.features.get(),
        thread_params_mode,
        config.bypass_hook_trust,
        &launch_choices,
    );
    if launch_choices.persistent_available {
        launch.disable_goals();
    }
    launch.service_tier = service_tier_resolution::launch_service_tier(
        launch.service_tier.take(),
        local_settings.notices.fast_default_opt_out,
        config.features.get(),
    );
    let mut params = thread_start_params_with_reviewer(
        launch,
        &config,
        thread_params_mode,
        remote_cwd_override.as_deref(),
        /*session_start_source*/ None,
        Some(&launch_choices),
    );
    apply_prewarm_reasoning_summary(&mut params, &config, &request_handle);
    let additional_dirs = std::mem::take(&mut launch_choices.additional_dirs);
    let caller = if thread_params_mode.settings_owner() == ThreadSettingsOwner::Client {
        thread_tool_transport
            .check_namespace(&request_handle, &config.cwd)
            .await?;
        launch_choices.configure(&mut params);
        launch_choices.apply_provider_fallback(&mut params);
        params.daybreak_enabled = (config.daybreak_enabled && !config.ephemeral).then_some(true);
        thread_tool_transport.configure(&mut params)
    } else {
        None
    };
    let (response, _history_support, task_tools_available) =
        request_thread_start_in_environment(&request_handle, request_id, params, environment)
            .await
            .map_err(|err| {
                bootstrap_request_error("thread/start failed during TUI bootstrap", err)
            })?;
    let convention = Platform::from_platform_os(request_handle.platform_os()).path_convention();
    let cwd = decode_thread_cwd(&response.cwd, convention)?;
    let (mut started, _) = started_thread_from_start_response(
        response,
        local_settings,
        &config,
        thread_params_mode,
        cwd,
    )
    .await?;
    if thread_params_mode == ThreadParamsMode::Embedded {
        confirm_added_directories(&started.session, &additional_dirs)?;
    }
    if let Some(caller) = caller {
        caller.bind(started.session.thread_id);
    }
    started.task_tools_available = task_tools_available;
    Ok(started)
}

pub(crate) fn confirm_added_directories(
    session: &ThreadSessionState,
    additions: &[PathBuf],
) -> Result<()> {
    for path in additions {
        let root = PathUri::from(AbsolutePathBuf::from_absolute_path(path)?);
        if !session.runtime_workspace_roots.contains(&root) {
            color_eyre::eyre::bail!(
                "The app server did not confirm --add-dir {}.",
                path.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn chatgpt_identity(account: &GetAccountResponse) -> Option<(String, String)> {
    Some((
        account.user_id.clone()?,
        account
            .workspace_routing
            .as_ref()?
            .chatgpt_account_id
            .clone(),
    ))
}

pub(crate) fn workspace_display(
    name: Option<String>,
    routing: Option<codex_app_server_protocol::WorkspaceRouting>,
) -> Option<String> {
    let name = name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control));
    let id = routing.map(|routing| routing.chatgpt_account_id);
    match (name, id) {
        (Some(name), Some(id)) => Some(format!("{name} ({id})")),
        (name, id) => name.or(id),
    }
}

pub(crate) fn status_account_display_from_auth_mode(
    auth_mode: Option<AuthMode>,
    plan_type: Option<codex_protocol::account::PlanType>,
) -> Option<StatusAccountDisplay> {
    match auth_mode {
        Some(AuthMode::ApiKey) => Some(StatusAccountDisplay::ApiKey),
        Some(AuthMode::Chatgpt)
        | Some(AuthMode::ChatgptAuthTokens)
        | Some(AuthMode::AgentIdentity)
        | Some(AuthMode::PersonalAccessToken) => Some(StatusAccountDisplay::ChatGpt {
            email: None,
            plan: plan_type.map(plan_type_display_name),
            workspace: None,
        }),
        Some(AuthMode::Headers)
        | Some(AuthMode::BedrockApiKey)
        | Some(AuthMode::BedrockAccessKeys) => None,
        None => None,
    }
}

pub(crate) fn model_preset_from_api_model(model: ApiModel) -> ModelPreset {
    let upgrade = model.upgrade.map(|upgrade_id| {
        let upgrade_info = model.upgrade_info.clone();
        ModelUpgrade {
            id: upgrade_id,
            migration_config_key: model.model.clone(),
            model_link: upgrade_info
                .as_ref()
                .and_then(|info| info.model_link.clone()),
            upgrade_copy: upgrade_info
                .as_ref()
                .and_then(|info| info.upgrade_copy.clone()),
            migration_markdown: upgrade_info.and_then(|info| info.migration_markdown),
            retirement_at: model
                .upgrade_info
                .as_ref()
                .and_then(|info| info.retirement_at)
                .and_then(|retirement_at| {
                    chrono::DateTime::<chrono::Utc>::from_timestamp(retirement_at, 0)
                }),
        }
    });

    ModelPreset {
        id: model.id,
        model: model.model,
        display_name: crate::model_catalog::format_model_display_name(&model.display_name),
        description: model.description,
        model_specialty: model.model_specialty,
        default_reasoning_effort: model.default_reasoning_effort,
        supported_reasoning_efforts: model
            .supported_reasoning_efforts
            .into_iter()
            .map(|effort| ReasoningEffortPreset {
                effort: effort.reasoning_effort,
                description: effort.description,
            })
            .collect(),
        supports_personality: false,
        additional_speed_tiers: model.additional_speed_tiers,
        service_tiers: model
            .service_tiers
            .into_iter()
            .map(|service_tier| ModelServiceTier {
                id: service_tier.id,
                name: service_tier.name,
                description: service_tier.description,
            })
            .collect(),
        default_service_tier: model.default_service_tier,
        available_access_programs: model.available_access_programs.map(Into::into),
        is_default: model.is_default,
        upgrade,
        show_in_picker: !model.hidden,
        multi_agent_version: None,
        availability_nux: model.availability_nux.map(|nux| ModelAvailabilityNux {
            message: nux.message,
        }),
        // `model/list` already returns models filtered for the active client/auth context.
        supported_in_api: true,
        input_modalities: model.input_modalities,
    }
}

fn approvals_reviewer_override_from_config(
    config: &Config,
) -> Option<codex_app_server_protocol::ApprovalsReviewer> {
    Some(config.approvals_reviewer.into())
}

fn remove_permission_config_overrides(config: &mut Option<HashMap<String, serde_json::Value>>) {
    if let Some(overrides) = config.as_mut() {
        for key in [
            "default_permissions",
            "permissions",
            "network",
            "sandbox_workspace_write",
        ] {
            overrides.remove(key);
        }
    }
    if config.as_ref().is_some_and(HashMap::is_empty) {
        *config = None;
    }
}

fn sandbox_mode_from_permission_profile(
    permission_profile: &PermissionProfile,
    cwd: &std::path::Path,
) -> Option<codex_app_server_protocol::SandboxMode> {
    match permission_profile {
        PermissionProfile::Disabled => {
            Some(codex_app_server_protocol::SandboxMode::DangerFullAccess)
        }
        PermissionProfile::External { .. } => None,
        PermissionProfile::Managed { .. } => {
            let file_system_policy = permission_profile.file_system_sandbox_policy();
            if file_system_policy.has_full_disk_write_access() {
                permission_profile
                    .network_sandbox_policy()
                    .is_enabled()
                    .then_some(codex_app_server_protocol::SandboxMode::DangerFullAccess)
            } else if file_system_policy.can_write_local_path_with_cwd(cwd, cwd) {
                Some(codex_app_server_protocol::SandboxMode::WorkspaceWrite)
            } else {
                Some(codex_app_server_protocol::SandboxMode::ReadOnly)
            }
        }
    }
}

pub(crate) fn permission_profile_is_safely_represented_by_sandbox_mode(
    permission_profile: &PermissionProfile,
    cwd: &std::path::Path,
) -> bool {
    let Some(sandbox_mode) = sandbox_mode_from_permission_profile(permission_profile, cwd) else {
        return false;
    };
    let projected_profile = match sandbox_mode {
        codex_app_server_protocol::SandboxMode::ReadOnly => PermissionProfile::read_only(),
        codex_app_server_protocol::SandboxMode::WorkspaceWrite => {
            PermissionProfile::from_runtime_permissions(
                &FileSystemSandboxPolicy::workspace_write(
                    &[],
                    /*exclude_tmpdir_env_var*/ false,
                    /*exclude_slash_tmp*/ false,
                )
                .with_workspace_write_cwd(cwd),
                NetworkSandboxPolicy::Restricted,
            )
        }
        codex_app_server_protocol::SandboxMode::DangerFullAccess => PermissionProfile::Disabled,
    };
    permission_profile.network_sandbox_policy() == projected_profile.network_sandbox_policy()
        && permission_profile
            .file_system_sandbox_policy()
            .is_semantically_equivalent_to(&projected_profile.file_system_sandbox_policy(), cwd)
}

fn permission_profile_id_from_active_profile(active: ActivePermissionProfile) -> String {
    active.id
}

/// Inherits settings for a child thread and prepares its first turn's permission override.
pub(crate) fn inherit_thread_start_settings(
    thread_start: &mut ThreadStartParams,
    source: ThreadResumeResponse,
) -> Result<TurnStartParams, String> {
    use codex_app_server_protocol::SandboxMode;

    thread_start.model = Some(source.model);
    thread_start.service_tier = Some(source.service_tier);
    thread_start.runtime_workspace_roots = Some(source.runtime_workspace_roots);
    thread_start.approval_policy = Some(source.approval_policy);
    thread_start.approvals_reviewer = Some(source.approvals_reviewer);
    thread_start.permissions = source.active_permission_profile.map(|profile| profile.id);
    if thread_start.permissions.is_some() {
        thread_start.sandbox = None;
        return Ok(TurnStartParams::default());
    }
    let source_permissions = source
        .sandbox
        .permission_profile_template()
        .map_err(|err| err.to_string())?;
    thread_start.sandbox = Some(match &source_permissions {
        PermissionProfile::Disabled => SandboxMode::DangerFullAccess,
        PermissionProfile::Managed { .. } => {
            if source_permissions
                .file_system_sandbox_policy()
                .entries
                .iter()
                .any(|entry| entry.access.can_write())
            {
                SandboxMode::WorkspaceWrite
            } else {
                SandboxMode::ReadOnly
            }
        }
        PermissionProfile::External { .. } => {
            return Err(
                "Cannot inherit an external sandbox without a permission profile".to_string(),
            );
        }
    });
    Ok(TurnStartParams {
        // Forward the server's writable roots in their original path convention.
        sandbox_policy: Some(source.sandbox),
        ..TurnStartParams::default()
    })
}

pub(crate) fn thread_started_with_read_only_sandbox(response: &ThreadStartResponse) -> bool {
    matches!(
        response.sandbox,
        codex_app_server_protocol::SandboxPolicy::ReadOnly { .. }
    )
}

pub(crate) fn turn_permissions_overrides(
    permissions_override: TurnPermissionsOverride,
    cwd: &std::path::Path,
) -> Result<(
    Option<codex_app_server_protocol::SandboxPolicy>,
    Option<String>,
)> {
    Ok(match permissions_override {
        TurnPermissionsOverride::Preserve => (None, None),
        TurnPermissionsOverride::ActiveProfile(active_permission_profile) => (
            None,
            Some(permission_profile_id_from_active_profile(
                active_permission_profile,
            )),
        ),
        TurnPermissionsOverride::LegacySandbox(permission_profile) => {
            let policy = permission_profile
                .to_legacy_sandbox_policy(cwd)
                .map_err(|_| UnsupportedLegacyPermissionProfile)?;
            let projected_profile =
                PermissionProfile::from_legacy_sandbox_policy_for_cwd(&policy, cwd);
            if !permission_profile
                .file_system_sandbox_policy()
                .is_semantically_equivalent_to(&projected_profile.file_system_sandbox_policy(), cwd)
            {
                return Err(UnsupportedLegacyPermissionProfile.into());
            }
            (Some(policy.into()), None)
        }
    })
}

fn permissions_selection_from_config(
    config: &Config,
    thread_params_mode: ThreadParamsMode,
) -> Option<String> {
    if matches!(thread_params_mode, ThreadParamsMode::Remote) {
        return None;
    }

    config
        .permissions
        .permission_profile_for_launch()
        .map(permission_profile_id_from_active_profile)
}

pub(crate) fn thread_start_params_from_config(
    launch: LaunchOverrides,
    config: &Config,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<&std::path::Path>,
    session_start_source: Option<ThreadStartSource>,
) -> ThreadStartParams {
    thread_start_params_with_reviewer(
        launch,
        config,
        thread_params_mode,
        remote_cwd_override,
        session_start_source,
        /*choices*/ None,
    )
}

pub(crate) fn reasoning_summary_from_config(
    config: &Config,
) -> Option<codex_protocol::config_types::ReasoningSummary> {
    config.model_reasoning_summary.or_else(|| {
        config
            .model_providers
            .get(&config.model_provider_id)
            .is_some_and(codex_model_provider_info::ModelProviderInfo::is_openai)
            .then_some(codex_protocol::config_types::ReasoningSummary::Auto)
    })
}

fn apply_prewarm_reasoning_summary(
    params: &mut ThreadStartParams,
    config: &Config,
    request_handle: &AppServerRequestHandle,
) {
    if matches!(request_handle, AppServerRequestHandle::InProcess(_))
        && config.model_reasoning_summary.is_none()
        && let Some(summary) = reasoning_summary_from_config(config)
    {
        params.config.get_or_insert_default().insert(
            "model_reasoning_summary".to_string(),
            serde_json::json!(summary),
        );
    }
}

fn thread_start_params_with_reviewer(
    mut launch: LaunchOverrides,
    config: &Config,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<&std::path::Path>,
    session_start_source: Option<ThreadStartSource>,
    choices: Option<&StartupLaunchChoices>,
) -> ThreadStartParams {
    if thread_params_mode.settings_owner() == ThreadSettingsOwner::Server {
        return ThreadStartParams {
            service_name: Some("codex_cloud".into()),
            model: launch.model,
            ..ThreadStartParams::default()
        };
    }
    let (sandbox, policy_source, reviewer_source) = match choices {
        Some(choices) => (
            &choices.sandbox,
            &choices.approval_policy,
            choices.approvals_reviewer,
        ),
        None => (
            &StartupSandbox::ResolvedConfig,
            &StartupApprovalPolicy::ResolvedConfig,
            StartupApprovalsReviewer::Config,
        ),
    };
    let (sandbox, permissions) = match sandbox {
        StartupSandbox::Server => (None, None),
        StartupSandbox::Mode(mode) => (Some(*mode), None),
        StartupSandbox::Profile(name) => (None, Some(name.clone())),
        StartupSandbox::ResolvedConfig => {
            match permissions_selection_from_config(config, thread_params_mode) {
                Some(name) => (None, Some(name)),
                None => (
                    sandbox_mode_from_permission_profile(
                        &config.permissions.effective_permission_profile(),
                        config.cwd.as_path(),
                    ),
                    None,
                ),
            }
        }
    };
    let model = launch.model.take();
    let service_tier = launch.service_tier.take();
    let overrides = launch.into_request();
    ThreadStartParams {
        model,
        model_provider: provider_selection::explicit_provider(config),
        service_tier,
        cwd: thread_cwd_from_config(config, thread_params_mode, remote_cwd_override),
        runtime_workspace_roots: thread_params_mode.workspace_roots_from_config(config),
        approval_policy: match policy_source {
            startup_launch::StartupApprovalPolicy::ResolvedConfig => {
                Some(config.permissions.approval_policy.value().into())
            }
            startup_launch::StartupApprovalPolicy::Invocation(policy) => *policy,
            startup_launch::StartupApprovalPolicy::Projectless(_) => None,
            startup_launch::StartupApprovalPolicy::ConfigOverride(_) => None,
        },
        approvals_reviewer: match reviewer_source {
            startup_launch::StartupApprovalsReviewer::Config => {
                approvals_reviewer_override_from_config(config)
            }
            startup_launch::StartupApprovalsReviewer::Invocation(reviewer) => reviewer,
        },
        sandbox,
        permissions,
        config: overrides,
        ephemeral: Some(config.ephemeral),
        history_mode: (!config.ephemeral).then_some(ThreadHistoryMode::Paginated),
        session_start_source,
        thread_source: Some(ThreadSource::User),
        developer_instructions: with_terminal_visualization_instructions(
            config, /*control_instructions*/ None,
        ),
        ..ThreadStartParams::default()
    }
}

fn thread_resume_params_from_config(
    mut launch: LaunchOverrides,
    config: Config,
    thread_id: ThreadId,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<&std::path::Path>,
    model_settings: ResumeModelSettings,
    permission_overrides: crate::resume_permissions::ResumePermissions,
) -> ThreadResumeParams {
    if thread_params_mode.settings_owner() == ThreadSettingsOwner::Server
        || matches!(
            model_settings,
            ResumeModelSettings::Navigate
                | ResumeModelSettings::PreserveExistingThread
                | ResumeModelSettings::Reconnect
                | ResumeModelSettings::PreserveSideConversation
        )
    {
        return ThreadResumeParams {
            thread_id: thread_id.to_string(),
            cwd: (model_settings == ResumeModelSettings::Navigate
                && thread_params_mode == ThreadParamsMode::Embedded)
                .then(|| config.cwd.to_string_lossy().into_owned()),
            developer_instructions: if model_settings
                == ResumeModelSettings::PreserveSideConversation
            {
                with_terminal_visualization_instructions(
                    &config,
                    config.developer_instructions.clone(),
                )
            } else {
                None
            },
            ..ThreadResumeParams::default()
        };
    }
    let permissions = permissions_selection_from_config(&config, thread_params_mode);
    let sandbox = permissions
        .is_none()
        .then(|| {
            sandbox_mode_from_permission_profile(
                &config.permissions.effective_permission_profile(),
                config.cwd.as_path(),
            )
        })
        .flatten();
    let (model, model_provider, effort) = match model_settings {
        ResumeModelSettings::Launch { model, effort } => (
            model,
            provider_selection::explicit_provider(&config),
            effort,
        ),
        ResumeModelSettings::RestoreFromThread
        | ResumeModelSettings::Navigate
        | ResumeModelSettings::PreserveExistingThread
        | ResumeModelSettings::Reconnect
        | ResumeModelSettings::PreserveSideConversation => (None, None, None),
    };
    launch.effort = effort;
    let service_tier = launch.service_tier.take();
    let config_overrides = launch.into_request();
    let mut params = ThreadResumeParams {
        thread_id: thread_id.to_string(),
        model,
        model_provider,
        service_tier,
        cwd: thread_cwd_from_config(&config, thread_params_mode, remote_cwd_override),
        runtime_workspace_roots: thread_params_mode.workspace_roots_from_config(&config),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        approvals_reviewer: approvals_reviewer_override_from_config(&config),
        sandbox,
        permissions,
        config: config_overrides,
        developer_instructions: with_terminal_visualization_instructions(
            &config, /*control_instructions*/ None,
        ),
        ..ThreadResumeParams::default()
    };
    if thread_params_mode == ThreadParamsMode::Remote || !permission_overrides.approval_policy {
        params.approval_policy = None;
    }
    if thread_params_mode == ThreadParamsMode::Remote || !permission_overrides.approvals_reviewer {
        params.approvals_reviewer = None;
    }
    if thread_params_mode == ThreadParamsMode::Remote || !permission_overrides.profile {
        params.sandbox = None;
        params.permissions = None;
        remove_permission_config_overrides(&mut params.config);
    }
    if !permission_overrides.workspace_roots {
        params.runtime_workspace_roots = None;
    }
    params
}

fn thread_fork_params_from_config(
    mut launch: LaunchOverrides,
    config: Config,
    thread_id: ThreadId,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<&std::path::Path>,
) -> ThreadForkParams {
    let permissions = permissions_selection_from_config(&config, thread_params_mode);
    let sandbox = permissions
        .is_none()
        .then(|| {
            sandbox_mode_from_permission_profile(
                &config.permissions.effective_permission_profile(),
                config.cwd.as_path(),
            )
        })
        .flatten();
    ThreadForkParams {
        thread_id: thread_id.to_string(),
        model: launch.model.take(),
        model_provider: provider_selection::explicit_provider(&config),
        service_tier: launch.service_tier.take(),
        cwd: thread_cwd_from_config(&config, thread_params_mode, remote_cwd_override),
        runtime_workspace_roots: thread_params_mode.workspace_roots_from_config(&config),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        approvals_reviewer: approvals_reviewer_override_from_config(&config),
        sandbox,
        permissions,
        config: launch.into_request(),
        base_instructions: config.base_instructions.clone().filter(|_| {
            !matches!(
                config.base_instructions_provenance,
                Some(BaseInstructionsProvenance::Model { .. })
            )
        }),
        developer_instructions: with_terminal_visualization_instructions(
            &config,
            config.developer_instructions.clone(),
        ),
        ephemeral: config.ephemeral,
        thread_source: Some(ThreadSource::User),
        ..ThreadForkParams::default()
    }
}

fn thread_cwd_from_config(
    config: &Config,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<&std::path::Path>,
) -> Option<String> {
    match thread_params_mode {
        ThreadParamsMode::Embedded => Some(config.cwd.to_string_lossy().to_string()),
        ThreadParamsMode::Remote | ThreadParamsMode::Cloud => {
            remote_cwd_override.map(|cwd| cwd.to_string_lossy().to_string())
        }
    }
}

async fn started_thread_from_start_response(
    mut response: ThreadStartResponse,
    local_settings: &LocalSettings,
    config: &Config,
    thread_params_mode: ThreadParamsMode,
    cwd: PathUri,
) -> Result<(AppServerStartedThread, Box<Thread>)> {
    let blocks_direct_input = thread_blocks_direct_input(&response.thread);
    let session = thread_session_state_from_thread_start_response(
        &response,
        local_settings,
        config,
        thread_params_mode,
        cwd,
    )
    .await
    .map_err(color_eyre::eyre::Report::msg)?;
    let started = AppServerStartedThread {
        session,
        turns: std::mem::take(&mut response.thread.turns),
        blocks_direct_input,
        task_tools_available: false,
    };
    Ok((started, Box::new(response.thread)))
}

async fn started_thread_from_resume_response(
    mut response: ThreadResumeResponse,
    local_settings: &LocalSettings,
    owner: ThreadSettingsOwner,
    cwd_convention: Option<PathConvention>,
) -> Result<AppServerStartedThread> {
    let blocks_direct_input = thread_blocks_direct_input(&response.thread);
    // Replay and interrupt routing both infer the active turn from hydrated history.
    // Match the server's interrupted-turn fallback when that history outlives the task.
    // An unanchored page can include a turn started after the resume status was read.
    if (response.thread.history_mode == ThreadHistoryMode::Legacy
        || response.turns_backwards_cursor.is_some())
        && !matches!(response.thread.status, ThreadStatus::Active { .. })
    {
        for turn in &mut response.thread.turns {
            if turn.status == TurnStatus::InProgress {
                turn.status = TurnStatus::Interrupted;
            }
        }
    }
    let session =
        thread_session_from_resume_response(&response, local_settings, owner, cwd_convention)
            .await
            .map_err(color_eyre::eyre::Report::msg)?;
    Ok(AppServerStartedThread {
        session,
        turns: response.thread.turns,
        blocks_direct_input,
        task_tools_available: false,
    })
}

async fn started_thread_from_fork_response(
    response: ThreadForkResponse,
    local_settings: &LocalSettings,
    cwd: PathUri,
) -> Result<AppServerStartedThread> {
    let blocks_direct_input = thread_blocks_direct_input(&response.thread);
    let session = thread_session_state_from_thread_fork_response(&response, local_settings, cwd)
        .await
        .map_err(color_eyre::eyre::Report::msg)?;
    Ok(AppServerStartedThread {
        session,
        turns: response.thread.turns,
        blocks_direct_input,
        task_tools_available: false,
    })
}

async fn thread_session_state_from_thread_start_response(
    response: &ThreadStartResponse,
    local_settings: &LocalSettings,
    config: &Config,
    thread_params_mode: ThreadParamsMode,
    cwd: PathUri,
) -> Result<ThreadSessionState, String> {
    let permission_profile = response
        .sandbox
        .permission_profile_for_cwd(&cwd)
        .map_err(|err| err.to_string())?;
    let mut session = thread_session_state_from_thread_response(
        &response.thread.id,
        response.thread.environments.as_deref(),
        response.thread.forked_from_id.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy,
        response.approvals_reviewer.to_core(),
        permission_profile.clone(),
        Some(permission_profile),
        response.active_permission_profile.clone().map(Into::into),
        cwd,
        decode_workspace_roots(
            reported_workspace_roots(&response.thread, &response.runtime_workspace_roots),
            thread_params_mode == ThreadParamsMode::Embedded,
        )?,
        response.instruction_source_path_uris(),
        response.reasoning_effort.clone(),
        local_settings,
    )
    .await?;
    if config
        .permissions
        .permission_profile()
        .file_system_sandbox_policy()
        .has_denied_read_restrictions()
        && let Some(confirmed) = &mut session.confirmed_permissions
    {
        // Even a confirmed built-in profile can inherit managed read denials.
        Arc::make_mut(confirmed).block_directory_fork = true;
    }
    session.daybreak_enabled = response
        .thread
        .daybreak_enabled
        .unwrap_or(response.thread.ephemeral && config.daybreak_enabled);
    Ok(session)
}

async fn thread_session_from_resume_response(
    response: &ThreadResumeResponse,
    local_settings: &LocalSettings,
    owner: ThreadSettingsOwner,
    cwd_convention: Option<PathConvention>,
) -> Result<ThreadSessionState, String> {
    let cwd = decode_thread_cwd(&response.cwd, cwd_convention).map_err(|err| err.to_string())?;
    // Cloud owns its rules. Probing matching paths on the client can block and describes
    // the wrong filesystem even when the server's paths look native.
    let permission_profile = match owner {
        ThreadSettingsOwner::Server => response.sandbox.permission_profile_template(),
        ThreadSettingsOwner::Client => response.sandbox.permission_profile_for_cwd(&cwd),
    }
    .map_err(|err| err.to_string())?;
    let mut session = thread_session_state_from_thread_response(
        &response.thread.id,
        response.thread.environments.as_deref(),
        response.thread.forked_from_id.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy,
        response.approvals_reviewer.to_core(),
        permission_profile.clone(),
        Some(permission_profile),
        response.active_permission_profile.clone().map(Into::into),
        cwd,
        decode_workspace_roots(
            reported_workspace_roots(&response.thread, &response.runtime_workspace_roots),
            /*local_start*/ false,
        )?,
        response.instruction_source_path_uris(),
        response.reasoning_effort.clone(),
        local_settings,
    )
    .await?;
    session.collaboration_mode = response.collaboration_mode.clone().map(Box::new);
    session.daybreak_enabled = response.thread.daybreak_enabled.unwrap_or(false);
    Ok(session)
}

async fn thread_session_state_from_thread_fork_response(
    response: &ThreadForkResponse,
    local_settings: &LocalSettings,
    cwd: PathUri,
) -> Result<ThreadSessionState, String> {
    let permission_profile = response
        .sandbox
        .permission_profile_for_cwd(&cwd)
        .map_err(|err| err.to_string())?;
    let mut session = thread_session_state_from_thread_response(
        &response.thread.id,
        response.thread.environments.as_deref(),
        response.thread.forked_from_id.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy,
        response.approvals_reviewer.to_core(),
        permission_profile.clone(),
        Some(permission_profile),
        response.active_permission_profile.clone().map(Into::into),
        cwd,
        decode_workspace_roots(
            reported_workspace_roots(&response.thread, &response.runtime_workspace_roots),
            /*local_start*/ false,
        )?,
        response.instruction_source_path_uris(),
        response.reasoning_effort.clone(),
        local_settings,
    )
    .await?;
    session.daybreak_enabled = response.thread.daybreak_enabled.unwrap_or(false);
    Ok(session)
}

// The server leaves the top-level list empty when there is no single default executor.
fn reported_workspace_roots<'a>(
    thread: &'a Thread,
    roots: &'a [LegacyAppPathString],
) -> &'a [LegacyAppPathString] {
    thread
        .environments
        .as_deref()
        .filter(|envs| envs.len() > 1)
        .and_then(|envs| {
            envs.iter()
                .find(|env| env.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID)
        })
        .map_or(roots, |env| env.runtime_workspace_roots.as_slice())
}

pub(crate) fn decode_workspace_roots(
    roots: &[LegacyAppPathString],
    local_start: bool,
) -> Result<Vec<PathUri>, String> {
    roots
        .iter()
        .cloned()
        .map(|root| {
            if local_start && root.as_path().is_absolute() {
                // Native conversion preserves tabs and newlines that URL parsing would strip.
                AbsolutePathBuf::try_from(root).map(PathUri::from)
            } else {
                PathUri::try_from(root)
            }
        })
        .collect::<Result<_, _>>()
        .map_err(|err| err.to_string())
}

pub(crate) fn decode_thread_cwd(
    cwd: &LegacyAppPathString,
    convention: Option<PathConvention>,
) -> Result<PathUri, LegacyAppPathStringError> {
    match convention {
        Some(convention) => cwd.to_path_uri(convention),
        None => PathUri::try_from(cwd.clone()),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "session mapping keeps explicit fields"
)]
async fn thread_session_state_from_thread_response(
    thread_id: &str,
    environments: Option<&[codex_app_server_protocol::ThreadEnvironment]>,
    forked_from_id: Option<String>,
    thread_name: Option<String>,
    rollout_path: Option<PathBuf>,
    model: String,
    model_provider_id: String,
    service_tier: Option<String>,
    approval_policy: AskForApproval,
    approvals_reviewer: codex_protocol::config_types::ApprovalsReviewer,
    permission_profile: PermissionProfile,
    confirmed_profile: Option<PermissionProfile>,
    active_permission_profile: Option<ActivePermissionProfile>,
    cwd: PathUri,
    runtime_workspace_roots: Vec<PathUri>,
    instruction_source_paths: Vec<PathUri>,
    reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    local_settings: &LocalSettings,
) -> Result<ThreadSessionState, String> {
    let thread_id = ThreadId::from_string(thread_id)
        .map_err(|err| format!("thread id `{thread_id}` is invalid: {err}"))?;
    let forked_from_id = forked_from_id
        .as_deref()
        .map(ThreadId::from_string)
        .transpose()
        .map_err(|err| format!("forked_from_id is invalid: {err}"))?;
    let history_config = codex_message_history::HistoryConfig::new(
        local_settings.codex_home.clone(),
        &local_settings.history,
    );
    let (log_id, entry_count) = codex_message_history::history_metadata(&history_config).await;
    Ok(ThreadSessionState {
        // Embedded execution settings can differ from the server's confirmed profile.
        confirmed_permissions: confirmed_profile.map(|profile| {
            Arc::new(crate::session_state::ConfirmedPermissions {
                block_directory_fork: false,
                profile,
                active: active_permission_profile.clone(),
                policy: approval_policy,
                reviewer: approvals_reviewer,
                cwd: cwd.clone(),
                roots: runtime_workspace_roots.clone(),
            })
        }),
        read_only_history: false,
        thread_settings_confirmed: true,
        daybreak_enabled: false,
        windows_sandbox_host: crate::windows_sandbox::host_from_environments(environments),
        default_environment_cwd: crate::session_state::default_environment_cwd(
            environments.unwrap_or_default(),
        ),
        thread_id,
        forked_from_id,
        fork_parent_title: None,
        thread_name,
        model,
        model_provider_id,
        service_tier,
        approval_policy,
        approvals_reviewer,
        permission_profile,
        active_permission_profile,
        cwd,
        runtime_workspace_roots,
        instruction_source_paths,
        reasoning_effort,
        collaboration_mode: None,
        message_history: Some(MessageHistoryMetadata {
            log_id,
            entry_count,
        }),
        network_proxy: None,
        rollout_path,
    })
}

pub(crate) fn app_server_rate_limit_snapshots(
    response: GetAccountRateLimitsResponse,
) -> Vec<RateLimitSnapshot> {
    let primary_limit_id = response.rate_limits.limit_id.clone();
    let mut snapshots = vec![response.rate_limits];
    if let Some(by_limit_id) = response.rate_limits_by_limit_id {
        snapshots.extend(by_limit_id.into_iter().filter_map(|(limit_id, snapshot)| {
            if primary_limit_id.as_deref().is_some_and(|primary_limit_id| {
                primary_limit_id == limit_id
                    || Some(primary_limit_id) == snapshot.limit_id.as_deref()
            }) {
                None
            } else {
                Some(snapshot)
            }
        }));
    }
    snapshots
}

#[cfg(test)]
#[path = "app_server_session/reasoning_defaults_tests.rs"]
mod reasoning_defaults_tests;

#[cfg(test)]
#[path = "app_server_session/workspace_roots_tests.rs"]
mod workspace_roots_tests;

#[cfg(test)]
#[path = "app_server_session/prompt_history_tests.rs"]
mod prompt_history_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy_core::config::ConfigBuilder;
    use crate::legacy_core::config::ConfigOverrides;
    use app_test_support::create_fake_paginated_rollout;
    use app_test_support::create_fake_rollout;
    use codex_app_server_protocol::ThreadItem;
    use codex_app_server_protocol::ThreadItemsListCursor;
    use codex_app_server_protocol::Turn;
    use codex_features::Feature;
    use codex_protocol::config_types::ReasoningSummary;
    use codex_protocol::config_types::ServiceTier;
    use codex_protocol::config_types::Verbosity;
    use codex_protocol::config_types::WebSearchMode;
    use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
    use codex_protocol::models::ManagedFileSystemPermissions;
    use codex_protocol::openai_models::ModelServiceTier;
    use codex_protocol::openai_models::ReasoningEffort;
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSpecialPath;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use codex_protocol::turn_input::CyberAccessProgram;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use codex_utils_path_uri::LegacyAppPathString;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use tempfile::TempDir;

    async fn build_config(temp_dir: &TempDir) -> Config {
        ConfigBuilder::default()
            .codex_home(temp_dir.path().to_path_buf())
            .build()
            .await
            .expect("config should build")
    }

    #[test]
    fn picker_views_use_distinct_request_id_namespaces() {
        let (client, _commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut session = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );
        let mut first = session.request_view();
        let mut second = session.request_view();

        let first_id = first.next_request_id();
        assert_ne!(session.next_request_id(), first_id);
        assert_ne!(first_id, second.next_request_id());
    }

    #[tokio::test]
    async fn picker_view_shutdown_preserves_live_event_stream() {
        let (client, _commands, events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let backend_id = crate::backend_id::BackendId::new();
        let mut session = AppServerSession::new(
            backend_id,
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );

        session.request_view().shutdown().await.unwrap();
        events
            .send(codex_app_server_client::AppServerEvent::Disconnected {
                message: "still live".to_string(),
            })
            .unwrap();

        let event = session.next_event().await.unwrap();
        assert_eq!(event.backend_id, backend_id);
        assert!(matches!(
            event.event,
            codex_app_server_client::AppServerEvent::Disconnected { .. }
        ));
    }

    #[tokio::test]
    async fn session_discards_ui_patches_and_keeps_text_before_routing() {
        use codex_app_server_protocol::AgentMessageDeltaNotification;

        let (client, _commands, events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut session = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );
        let expected = AgentMessageDeltaNotification {
            thread_id: ThreadId::new().to_string(),
            turn_id: "turn".into(),
            item_id: "answer".into(),
            delta: "Hello".into(),
            delta_encoded: None,
        };
        let send_delta = |text: &str| {
            let mut delta = expected.clone();
            delta.delta = text.into();
            events
                .send(AppServerEvent::ServerNotification(Box::new(
                    ServerNotification::AgentMessageDelta(delta),
                )))
                .unwrap();
        };
        send_delta("");
        assert!(session.next_event().now_or_never().is_none());

        send_delta("Hello");
        send_delta("");
        drop(events);

        let AppServerEvent::ServerNotification(notification) =
            session.next_event().await.unwrap().event
        else {
            panic!("expected a notification");
        };
        let ServerNotification::AgentMessageDelta(delta) = *notification else {
            panic!("expected a text delta");
        };
        assert_eq!(delta, expected);
        assert!(session.next_event().await.is_none());
    }

    #[tokio::test]
    async fn bootstrap_reuses_prefetched_account_without_another_account_read() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let mut config = build_config(&codex_home).await;
        let mut catalog = codex_models_manager::bundled_models_response()?;
        for model in &mut catalog.models {
            model.available_access_programs = Some(crate::test_support::DAYBREAK_PROGRAMS.clone());
        }
        config.model_catalog = Some(catalog);
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;
        let next_request_id = app_server.next_request_id;
        let account = GetAccountResponse {
            user_id: None,
            workspace_routing: None,
            account: Some(Account::Chatgpt {
                email: Some("teammate@openai.com".to_string()),
                plan_type: codex_protocol::account::PlanType::Plus,
                workspace_name: None,
            }),
            requires_openai_auth: true,
        };

        let bootstrap = app_server.bootstrap_with_account(&config, account).await?;

        assert_eq!(app_server.next_request_id, next_request_id + 2);
        assert_eq!(
            (
                bootstrap.account_email.as_deref(),
                bootstrap.auth_mode,
                bootstrap.plan_type,
                bootstrap.feedback_audience,
                bootstrap.has_chatgpt_account,
            ),
            (
                Some("teammate@openai.com"),
                Some(TelemetryAuthMode::Chatgpt),
                Some(codex_protocol::account::PlanType::Plus),
                FeedbackAudience::OpenAiEmployee,
                true,
            )
        );

        // Account-specific catalog filtering at startup and before/after thread creation.
        let models = bootstrap.available_models;
        assert!(
            models
                .iter()
                .any(|model| model.available_access_programs.is_some())
        );
        let client_home = tempfile::tempdir()?;
        let key = "features.api_key_cyber_access_programs";
        for (server_enabled, cli_override, forwarding_enabled) in [
            (false, None, false),
            (true, None, true),
            (false, Some(true), true),
            (true, Some(false), false),
        ] {
            std::fs::write(
                codex_home.path().join("config.toml"),
                format!("[features]\napi_key_cyber_access_programs = {server_enabled}\n"),
            )?;
            let client_config = ConfigBuilder::default()
                .codex_home(client_home.path().to_path_buf())
                .cli_overrides(
                    cli_override
                        .into_iter()
                        .map(|value| (key.into(), value.into()))
                        .collect(),
                )
                .build()
                .await?;
            let api_key = app_server
                .bootstrap_with_account(
                    &client_config,
                    GetAccountResponse {
                        user_id: None,
                        account: Some(Account::ApiKey {}),
                        requires_openai_auth: true,
                        workspace_routing: None,
                    },
                )
                .await?;
            let mut expected = models.clone();
            if !forwarding_enabled {
                for model in &mut expected {
                    model.available_access_programs = None;
                }
            }
            assert_eq!(api_key.available_models, expected);
            // Command-backed tokens have no account/read identity but use the same
            // server forwarding gate as API keys, even when the client flag is on.
            let mut command_config = client_config.clone();
            command_config.model_provider_id = "proxy".into();
            command_config.model_provider =
                toml::from_str(crate::test_support::COMMAND_AUTH_PROXY)?;
            command_config
                .model_providers
                .insert("proxy".into(), command_config.model_provider.clone());
            if cli_override.is_none() {
                command_config
                    .features
                    .enable(Feature::ApiKeyCyberAccessPrograms)?;
            }
            let command_auth = app_server
                .bootstrap_with_account(
                    &command_config,
                    GetAccountResponse {
                        user_id: None,
                        account: None,
                        requires_openai_auth: false,
                        workspace_routing: None,
                    },
                )
                .await?;
            assert_eq!(command_auth.available_models, expected);
            let thread = app_server.start_thread(&client_config).await?;
            let refreshed = app_server
                .constrain_api_key_models(
                    &client_config,
                    Some(thread.session.thread_id),
                    /*requirements*/ None,
                    models.clone(),
                )
                .await;
            assert_eq!(refreshed, expected);
        }
        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn bootstrap_reads_account_when_no_prefetched_account_is_available() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let config = build_config(&codex_home).await;
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;
        let next_request_id = app_server.next_request_id;

        app_server.bootstrap(&config).await?;

        assert_eq!(app_server.next_request_id, next_request_id + 3);
        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cloud_bootstrap_waits_for_the_thread_to_supply_its_model() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let mut config = build_config(&codex_home).await;
        config.model = Some("local-only-model".to_string());
        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 3);
        let mut app_server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );
        let account = GetAccountResponse {
            user_id: None,
            account: Some(Account::Chatgpt {
                email: Some("teammate@openai.com".to_string()),
                plan_type: codex_protocol::account::PlanType::Plus,
                workspace_name: None,
            }),
            requires_openai_auth: true,
            workspace_routing: None,
        };

        let (bootstrap, ()) =
            tokio::join!(app_server.bootstrap_with_account(&config, account), async {
                for _ in 0..2 {
                    let command = commands.recv().await.expect("bootstrap request");
                    let codex_app_server_client::CloudOperation::Request(request) =
                        command.operation
                    else {
                        panic!("expected bootstrap request")
                    };
                    let result = match *request {
                        ClientRequest::ConfigRequirementsRead { .. } => Err(JSONRPCErrorError {
                            code: JSONRPC_METHOD_NOT_FOUND,
                            message: "method not found".to_string(),
                            data: None,
                        }),
                        ClientRequest::CollaborationModeList { .. } => {
                            Ok(serde_json::json!({"data": []}))
                        }
                        request => panic!("unexpected bootstrap request: {request:?}"),
                    };
                    command.response.send(Ok(result)).unwrap();
                }
            });
        let bootstrap = bootstrap?;

        assert_eq!(bootstrap.default_model, None);
        assert!(bootstrap.available_models.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn bootstrap_empty_catalog_reports_configuration_error() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let mut config = build_config(&codex_home).await;
        config.model = None;
        config.model_catalog = Some(codex_protocol::openai_models::ModelsResponse::default());
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;

        let error = app_server
            .bootstrap(&config)
            .await
            .err()
            .expect("bootstrap requires a model");
        insta::assert_snapshot!(error.to_string(), @"No models are available. Set `model` explicitly or check your model catalog configuration.");

        app_server.shutdown().await?;
        Ok(())
    }

    fn rate_limit_snapshot(limit_id: &str) -> RateLimitSnapshot {
        RateLimitSnapshot {
            limit_id: Some(limit_id.to_string()),
            limit_name: None,
            normal_model_slug: None,
            primary: Some(codex_app_server_protocol::RateLimitWindow {
                used_percent: 0,
                window_duration_mins: Some(10_080),
                resets_at: None,
            }),
            secondary: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            plan_type: None,
            rate_limit_reached_type: None,
        }
    }

    fn api_model_with_upgrade_retirement_at(retirement_at: Option<i64>) -> ApiModel {
        ApiModel {
            id: "model-id".to_string(),
            model: "current-model".to_string(),
            upgrade: Some("replacement-model".to_string()),
            upgrade_info: Some(codex_app_server_protocol::ModelUpgradeInfo {
                model: "replacement-model".to_string(),
                upgrade_copy: None,
                model_link: None,
                migration_markdown: None,
                retirement_at,
            }),
            availability_nux: None,
            display_name: "Current model".to_string(),
            description: "A test model".to_string(),
            model_specialty: None,
            hidden: false,
            supported_reasoning_efforts: Vec::new(),
            default_reasoning_effort: ReasoningEffort::Medium,
            input_modalities: Vec::new(),
            supports_personality: false,
            multi_agent_version: None,
            additional_speed_tiers: Vec::new(),
            service_tiers: Vec::new(),
            default_service_tier: None,
            available_access_programs: None,
            is_default: false,
        }
    }

    #[test]
    fn model_preset_from_api_model_preserves_upgrade_retirement_at() {
        let retirement_at = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .expect("valid RFC 3339 timestamp")
            .with_timezone(&chrono::Utc);
        let expected_upgrade = |retirement_at| {
            Some(ModelUpgrade {
                id: "replacement-model".to_string(),
                migration_config_key: "current-model".to_string(),
                model_link: None,
                upgrade_copy: None,
                migration_markdown: None,
                retirement_at,
            })
        };

        assert_eq!(
            vec![
                model_preset_from_api_model(api_model_with_upgrade_retirement_at(Some(
                    retirement_at.timestamp(),
                )))
                .upgrade,
                model_preset_from_api_model(api_model_with_upgrade_retirement_at(
                    /*retirement_at*/ None,
                ))
                .upgrade,
                model_preset_from_api_model(api_model_with_upgrade_retirement_at(Some(i64::MAX)))
                    .upgrade,
            ],
            vec![
                expected_upgrade(Some(retirement_at)),
                expected_upgrade(None),
                expected_upgrade(None),
            ]
        );
    }

    #[test]
    fn app_server_rate_limit_snapshots_deduplicates_top_level_limit_from_map() {
        let response = GetAccountRateLimitsResponse {
            ordinary_usage_allowed: None,
            account_id: None,
            rate_limit_upsell: None,
            rate_limits: rate_limit_snapshot("codex"),
            rate_limits_by_limit_id: Some(HashMap::from([
                ("codex".to_string(), rate_limit_snapshot("codex")),
                ("other".to_string(), rate_limit_snapshot("other")),
            ])),
            rate_limit_reset_credits: None,
        };

        let snapshots = app_server_rate_limit_snapshots(response);

        assert_eq!(
            snapshots
                .iter()
                .map(|snapshot| snapshot.limit_id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("codex"), Some("other")]
        );
    }

    #[test]
    fn thread_settings_update_compat_detects_unsupported_errors() {
        let cases = [
            (JSONRPC_METHOD_NOT_FOUND, "method not found", true),
            (
                JSONRPC_INVALID_REQUEST,
                "thread/settings/update requires experimentalApi capability",
                true,
            ),
            (
                JSONRPC_INVALID_REQUEST,
                "Invalid request: unknown variant `thread/settings/update`",
                true,
            ),
            (JSONRPC_INVALID_REQUEST, "invalid thread id", false),
        ];

        for (code, message, expected) in cases {
            let source = JSONRPCErrorError {
                code,
                data: None,
                message: message.to_string(),
            };
            assert_eq!(
                is_method_unsupported(&source, THREAD_SETTINGS_UPDATE_METHOD),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn history_pagination_compat_detects_unsupported_server_fields() {
        let cases = [
            (JSONRPC_INVALID_PARAMS, "unknown field `historyMode`", true),
            (
                JSONRPC_INVALID_REQUEST,
                "thread/resume.excludeTurns requires experimentalApi capability",
                true,
            ),
            (
                JSONRPC_INVALID_REQUEST,
                "thread/fork.excludeTurns requires experimentalApi capability",
                true,
            ),
            (
                JSONRPC_METHOD_NOT_FOUND,
                "unknown method thread/turns/list",
                true,
            ),
            (JSONRPC_METHOD_NOT_FOUND, "method not found", true),
            (
                JSONRPC_INVALID_PARAMS,
                "unknown variant \"paginated\", expected \"legacy\"",
                true,
            ),
            (
                JSONRPC_INVALID_PARAMS,
                "invalid enum value `paginated`",
                true,
            ),
            (
                JSONRPC_INVALID_PARAMS,
                "paginated thread was not found",
                false,
            ),
            (JSONRPC_INVALID_PARAMS, "invalid thread id", false),
        ];

        for (code, message, expected) in cases {
            let source = JSONRPCErrorError {
                code,
                data: None,
                message: message.to_string(),
            };
            assert_eq!(
                is_history_pagination_unsupported(&source),
                expected,
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn ephemeral_thread_start_does_not_request_paginated_history() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&temp_dir).await;
        config.ephemeral = true;

        let params = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            &config,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );

        assert_eq!(params.ephemeral, Some(true));
        assert_eq!(params.history_mode, None);
    }

    #[tokio::test]
    async fn cloud_start_resume_and_turn_leave_settings_server_owned() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&temp_dir).await;
        config.base_instructions = Some("local base instructions".to_string());
        config.developer_instructions = Some("local developer instructions".to_string());
        config.daybreak_enabled = true;
        config.ephemeral = true;
        let thread_id = ThreadId::new();
        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let request_handle = AppServerClient::Cloud(client).request_handle();
        let mut launch_choices = StartupLaunchChoices::default();
        launch_choices.model = Some("explicit-model".to_string());
        launch_choices.effort = Some(serde_json::json!("high"));
        let local_settings = crate::test_support::client_settings(&config);

        let (start, sent_params) = tokio::join!(
            start_thread_with_request_handle(
                request_handle.clone(),
                &local_settings,
                config.clone(),
                ThreadParamsMode::Cloud,
                Some(std::path::PathBuf::from("/local/workspace")),
                ThreadToolTransport::Dynamic,
                launch_choices.clone(),
            ),
            async {
                let command = commands.recv().await.expect("cloud thread start");
                let codex_app_server_client::CloudOperation::Request(request) = command.operation
                else {
                    panic!("expected cloud request")
                };
                let ClientRequest::ThreadStart { params, .. } = *request else {
                    panic!("expected thread/start request")
                };
                command
                    .response
                    .send(Ok(Err(JSONRPCErrorError {
                        code: JSONRPC_INVALID_PARAMS,
                        data: None,
                        message: "stop after recording request".to_string(),
                    })))
                    .expect("startup should still be waiting for its response");
                params
            },
        );
        let _ = start.expect_err("recording response should stop startup");
        launch_choices.cloud_environment = Some(
            codex_app_server_client::EnvironmentSelection::Saved("ws~asenvcfg_saved".into()),
        );
        let (selected_start, selection) = tokio::join!(
            start_thread_with_request_handle(
                request_handle,
                &local_settings,
                config.clone(),
                ThreadParamsMode::Cloud,
                /*remote_cwd_override*/ None,
                ThreadToolTransport::Dynamic,
                launch_choices,
            ),
            async {
                let command = commands.recv().await.expect("selected Cloud startup");
                let codex_app_server_client::CloudOperation::StartThreadWithEnvironment {
                    environment,
                    params,
                    ..
                } = command.operation
                else {
                    panic!("expected selected Cloud environment")
                };
                command
                    .response
                    .send(Ok(Err(JSONRPCErrorError {
                        code: JSONRPC_INVALID_PARAMS,
                        data: None,
                        message: "stop after recording request".into(),
                    })))
                    .unwrap();
                let codex_app_server_client::EnvironmentSelection::Saved(id) = environment else {
                    panic!("expected saved environment")
                };
                (id, *params)
            },
        );
        let _ = selected_start.expect_err("recording response should stop startup");
        assert_eq!(
            selection,
            ("ws~asenvcfg_saved".to_string(), sent_params.clone())
        );
        config.model = Some("local-config-model".to_string());
        assert_eq!(
            thread_start_params_from_config(
                LaunchOverrides::for_session(&config, ThreadParamsMode::Cloud),
                &config,
                ThreadParamsMode::Cloud,
                /*remote_cwd_override*/ None,
                /*session_start_source*/ None,
            ),
            ThreadStartParams {
                service_name: Some("codex_cloud".into()),
                ..Default::default()
            }
        );
        let resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Cloud),
            config,
            thread_id,
            ThreadParamsMode::Cloud,
            Some(std::path::Path::new("/local/workspace")),
            ResumeModelSettings::Launch {
                model: None,
                effort: None,
            },
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );

        assert_eq!(
            sent_params,
            ThreadStartParams {
                service_name: Some("codex_cloud".into()),
                model: Some("explicit-model".to_string()),
                ..Default::default()
            }
        );
        assert_eq!(
            resume,
            ThreadResumeParams {
                thread_id: thread_id.to_string(),
                ..ThreadResumeParams::default()
            }
        );

        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut app_server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );
        let client_user_message_id = "local-message-id".to_string();
        let input = vec![UserInput::Text {
            text: "hello from the TUI".to_string(),
            text_elements: Vec::new(),
        }];
        let output_schema = serde_json::json!({"type": "string"});
        let (turn, sent_params) = tokio::join!(
            app_server.turn_start(
                thread_id,
                "user",
                client_user_message_id.clone(),
                input.clone(),
                test_path_buf("/local/workspace"),
                Some(codex_app_server_protocol::AskForApproval::Never),
                Some(codex_app_server_protocol::ApprovalsReviewer::User),
                TurnPermissionsOverride::ActiveProfile(ActivePermissionProfile::new(
                    "local-permission-profile".to_string(),
                )),
                "local-model".to_string(),
                Some(ReasoningEffort::High),
                Some(ReasoningSummary::Detailed),
                Some(Some("local-service-tier".to_string())),
                Some(codex_protocol::config_types::CollaborationMode {
                    mode: codex_protocol::config_types::ModeKind::Plan,
                    settings: codex_protocol::config_types::Settings {
                        model: "local-plan-model".to_string(),
                        reasoning_effort: Some(ReasoningEffort::High),
                        developer_instructions: Some("local plan instructions".to_string()),
                    },
                }),
                Some(output_schema.clone()),
                Some(CyberAccessProgram::DaybreakBlue.into()),
                /*cloud_selection*/ None,
            ),
            async {
                let command = commands.recv().await.expect("cloud turn start");
                let codex_app_server_client::CloudOperation::Request(request) = command.operation
                else {
                    panic!("expected cloud request")
                };
                let ClientRequest::TurnStart { params, .. } = *request else {
                    panic!("expected turn/start request")
                };
                command
                    .response
                    .send(Ok(Err(JSONRPCErrorError {
                        code: JSONRPC_INVALID_PARAMS,
                        data: None,
                        message: "stop after recording request".to_string(),
                    })))
                    .expect("turn start should still be waiting for its response");
                params
            },
        );
        let _ = turn.expect_err("recording response should stop turn start");
        assert_eq!(
            sent_params,
            TurnStartParams {
                thread_id: thread_id.to_string(),
                client_user_message_id: Some(client_user_message_id),
                input,
                turn_trigger: Some("user".to_string()),
                output_schema: Some(output_schema),
                cyber_access_program: Some(CyberAccessProgram::DaybreakBlue.into()),
                ..TurnStartParams::default()
            }
        );
    }

    #[tokio::test]
    async fn shared_thread_start_preserves_explicit_session_overrides() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let workspace = codex_home.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        std::fs::write(
            codex_home.path().join("config.toml"),
            "sandbox_mode = \"workspace-write\"\n[sandbox_workspace_write]\nnetwork_access = true\n",
        )?;
        let server_config = build_config(&codex_home).await;
        let config = ConfigBuilder::default()
            .codex_home(codex_home.path().to_path_buf())
            .harness_overrides(ConfigOverrides {
                cwd: Some(workspace.clone()),
                ..ConfigOverrides::default()
            })
            .cli_overrides(vec![
                (
                    "suppress_unstable_features_warning".to_string(),
                    toml::Value::Boolean(true),
                ),
                (
                    "features.multi_agent_mode".to_string(),
                    toml::Value::Boolean(true),
                ),
                (
                    "sandbox_workspace_write.network_access".to_string(),
                    toml::Value::Boolean(false),
                ),
                (
                    "instructions".to_string(),
                    toml::Value::String("unsafe ".repeat(10_000)),
                ),
                ("model".to_string(), "gpt-5".into()),
                ("approval_policy".to_string(), "never".into()),
            ])
            .build()
            .await?;

        let params = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            &config,
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );

        let overrides = params.config.unwrap_or_default();
        assert_eq!(
            (
                overrides.get("features").cloned(),
                overrides.get("sandbox_workspace_write").cloned(),
                overrides.get("instructions").cloned(),
                overrides.get("suppress_unstable_features_warning").cloned(),
            ),
            (
                Some(serde_json::json!({ "multi_agent_mode": true })),
                Some(serde_json::json!({ "network_access": false })),
                None,
                Some(serde_json::json!(true)),
            )
        );
        for mode in [ThreadParamsMode::Embedded, ThreadParamsMode::Remote] {
            let mut app_server =
                crate::start_embedded_app_server_for_picker(&server_config).await?;
            app_server.thread_params_mode = mode;
            app_server.remote_cwd_override = Some(workspace.clone());

            let started = app_server.start_thread(&config).await?;

            let expected_profile = match mode {
                ThreadParamsMode::Embedded => config.permissions.effective_permission_profile(),
                ThreadParamsMode::Remote | ThreadParamsMode::Cloud => started
                    .session
                    .confirmed_permissions
                    .as_ref()
                    .unwrap()
                    .profile
                    .clone(),
            };
            assert_eq!(started.session.permission_profile, expected_profile);
            assert_eq!(
                (
                    started.session.permission_profile.network_sandbox_policy(),
                    started.session.model.as_str(),
                    started.session.approval_policy,
                    started.session.cwd.to_path_buf().as_path(),
                ),
                (
                    NetworkSandboxPolicy::Restricted,
                    "gpt-5",
                    AskForApproval::Never,
                    workspace.as_path(),
                )
            );
            app_server.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn thread_start_params_include_cwd_for_embedded_sessions() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = ConfigBuilder::default()
            .codex_home(temp_dir.path().to_path_buf())
            .harness_overrides(ConfigOverrides {
                default_permissions: Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string()),
                ..ConfigOverrides::default()
            })
            .build()
            .await
            .expect("config should build");

        let params = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            &config,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );

        assert_eq!(params.cwd, Some(config.cwd.to_string_lossy().to_string()));
        assert_eq!(
            params.runtime_workspace_roots,
            Some(LegacyAppPathString::from_abs_paths(&config.workspace_roots))
        );
        assert_eq!(params.sandbox, None);
        assert_eq!(
            params.permissions,
            config
                .permissions
                .active_permission_profile()
                .map(permission_profile_id_from_active_profile)
        );
        assert_eq!(params.model_provider, None);
        assert_eq!(params.thread_source, Some(ThreadSource::User));
        assert_eq!(params.dynamic_tools, None);
    }

    #[tokio::test]
    async fn thread_start_params_can_mark_clear_source() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;

        let params = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            &config,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            Some(ThreadStartSource::Clear),
        );

        assert_eq!(params.session_start_source, Some(ThreadStartSource::Clear));
    }

    #[test]
    fn embedded_turn_permissions_use_active_profile_selection() {
        let cwd = test_path_buf("/workspace/project").abs();
        let active_permission_profile =
            ActivePermissionProfile::new(BUILT_IN_PERMISSION_PROFILE_WORKSPACE);
        let expected_permissions =
            permission_profile_id_from_active_profile(active_permission_profile.clone());

        let (sandbox_policy, permissions) = turn_permissions_overrides(
            TurnPermissionsOverride::ActiveProfile(active_permission_profile),
            cwd.as_path(),
        )
        .expect("active permission profile should be supported");

        assert_eq!(sandbox_policy, None);
        assert_eq!(permissions, Some(expected_permissions));
    }

    #[test]
    fn embedded_turn_permissions_select_profile_id_only() {
        let cwd = test_path_buf("/workspace/project").abs();
        let active_permission_profile =
            ActivePermissionProfile::new(BUILT_IN_PERMISSION_PROFILE_WORKSPACE);

        let (sandbox_policy, permissions) = turn_permissions_overrides(
            TurnPermissionsOverride::ActiveProfile(active_permission_profile),
            cwd.as_path(),
        )
        .expect("active permission profile should be supported");

        assert_eq!(sandbox_policy, None);
        assert_eq!(
            permissions,
            Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string())
        );
    }

    #[test]
    fn turn_permissions_preserve_thread_permissions_without_override() {
        let cwd = test_path_buf("/workspace/project").abs();

        let (sandbox_policy, permissions) =
            turn_permissions_overrides(TurnPermissionsOverride::Preserve, cwd.as_path())
                .expect("preserving permissions should be supported");

        assert_eq!(sandbox_policy, None);
        assert_eq!(permissions, None);
    }

    #[test]
    fn legacy_turn_permissions_project_to_sandbox_when_explicitly_overridden() {
        let cwd = test_path_buf("/workspace/project").abs();

        let (sandbox_policy, permissions) = turn_permissions_overrides(
            TurnPermissionsOverride::LegacySandbox(PermissionProfile::read_only()),
            cwd.as_path(),
        )
        .expect("read-only permission profile should be supported");

        assert_eq!(
            sandbox_policy,
            Some(codex_app_server_protocol::SandboxPolicy::ReadOnly {
                network_access: false
            })
        );
        assert_eq!(permissions, None);
    }

    #[test]
    fn legacy_turn_permissions_preserve_workspace_write() {
        let cwd = test_path_buf("/workspace/project").abs();

        let (sandbox_policy, permissions) = turn_permissions_overrides(
            TurnPermissionsOverride::LegacySandbox(PermissionProfile::workspace_write()),
            cwd.as_path(),
        )
        .expect("workspace-write permission profile should be supported");

        assert_eq!(
            sandbox_policy,
            Some(codex_app_server_protocol::SandboxPolicy::WorkspaceWrite {
                writable_roots: Vec::new(),
                network_access: false,
                exclude_tmpdir_env_var: false,
                exclude_slash_tmp: false,
            })
        );
        assert_eq!(permissions, None);
    }

    #[test]
    fn legacy_turn_permissions_reject_non_cwd_write_roots() {
        let cwd = test_path_buf("/workspace/project").abs();
        let extra_root = test_path_buf("/workspace/extra").abs();
        let permission_profile = PermissionProfile::Managed {
            network: NetworkSandboxPolicy::Restricted,
            file_system: ManagedFileSystemPermissions::Restricted {
                entries: vec![
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Special {
                            value: FileSystemSpecialPath::Root,
                        },
                        access: FileSystemAccessMode::Read,
                        missing_path_behavior: None,
                    },
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Path {
                            path: extra_root.into(),
                        },
                        access: FileSystemAccessMode::Write,
                        missing_path_behavior: None,
                    },
                ],
                glob_scan_max_depth: None,
            },
        };

        let error = turn_permissions_overrides(
            TurnPermissionsOverride::LegacySandbox(permission_profile),
            cwd.as_path(),
        )
        .expect_err("non-cwd write roots must not grant cwd write access");

        assert_eq!(
            error.to_string(),
            "the selected permission profile cannot be safely represented by the legacy app-server sandbox policy; select a named or legacy-compatible permission profile"
        );
    }

    #[test]
    fn legacy_turn_permissions_reject_restrictions_lost_by_projection() {
        let cwd = test_path_buf("/workspace/project").abs();
        let docs = test_path_buf("/workspace/project/docs").abs();

        for (path, access) in [
            (
                FileSystemPath::Path {
                    path: docs.clone().into(),
                },
                FileSystemAccessMode::Read,
            ),
            (
                FileSystemPath::Path { path: docs.into() },
                FileSystemAccessMode::Deny,
            ),
            (
                FileSystemPath::GlobPattern {
                    pattern: "**/*.secret".to_string(),
                },
                FileSystemAccessMode::Deny,
            ),
        ] {
            let mut permission_profile = PermissionProfile::workspace_write();
            let PermissionProfile::Managed {
                file_system: ManagedFileSystemPermissions::Restricted { entries, .. },
                ..
            } = &mut permission_profile
            else {
                unreachable!("workspace-write profiles use restricted managed permissions");
            };
            entries.push(FileSystemSandboxEntry {
                path,
                access,
                missing_path_behavior: None,
            });

            assert!(
                permission_profile
                    .to_legacy_sandbox_policy_template()
                    .is_err()
            );

            let error = turn_permissions_overrides(
                TurnPermissionsOverride::LegacySandbox(permission_profile),
                cwd.as_path(),
            )
            .expect_err("legacy projection must not discard filesystem restrictions");

            assert!(
                error
                    .downcast_ref::<UnsupportedLegacyPermissionProfile>()
                    .is_some()
            );
        }
    }

    #[test]
    fn remote_turn_permissions_preserve_active_profile_selection() {
        let cwd = test_path_buf("/workspace/project").abs();
        let active_permission_profile = ActivePermissionProfile::new("strict");
        let expected_permissions =
            permission_profile_id_from_active_profile(active_permission_profile.clone());

        let (sandbox_policy, permissions) = turn_permissions_overrides(
            TurnPermissionsOverride::ActiveProfile(active_permission_profile),
            cwd.as_path(),
        )
        .expect("active permission profile should be supported");

        assert_eq!(sandbox_policy, None);
        assert_eq!(permissions, Some(expected_permissions));
    }

    #[tokio::test]
    async fn thread_lifecycle_params_omit_local_paths_for_remote_sessions() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let thread_id = ThreadId::new();
        let expected_sandbox = sandbox_mode_from_permission_profile(
            &config.permissions.effective_permission_profile(),
            config.cwd.as_path(),
        );

        let start = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            &config,
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );
        let resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            config.clone(),
            thread_id,
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
            ResumeModelSettings::Launch {
                model: None,
                effort: None,
            },
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );
        let fork = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            config,
            thread_id,
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
        );

        assert_eq!(start.cwd, None);
        assert_eq!(resume.cwd, None);
        assert_eq!(fork.cwd, None);
        assert_eq!(start.runtime_workspace_roots, None);
        assert_eq!(resume.runtime_workspace_roots, None);
        assert_eq!(fork.runtime_workspace_roots, None);
        assert_eq!(start.model_provider, None);
        assert_eq!(resume.model_provider, None);
        assert_eq!(fork.model_provider, None);
        assert_eq!(start.sandbox, expected_sandbox);
        assert_eq!(resume.sandbox, None);
        assert_eq!(resume.approval_policy, None);
        assert_eq!(resume.approvals_reviewer, None);
        assert_eq!(fork.sandbox, expected_sandbox);
        assert_eq!(start.permissions, None);
        assert_eq!(resume.permissions, None);
        assert_eq!(fork.permissions, None);
        assert_eq!(start.thread_source, Some(ThreadSource::User));
        assert_eq!(fork.thread_source, Some(ThreadSource::User));
    }

    #[tokio::test]
    async fn remote_resume_params_keep_cwd_without_overriding_saved_permissions() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let remote_cwd = if cfg!(windows) {
            std::path::PathBuf::from("/srv/remote/project")
        } else {
            std::path::PathBuf::from(r"C:\remote\project")
        };

        let resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            config,
            ThreadId::new(),
            ThreadParamsMode::Remote,
            Some(remote_cwd.as_path()),
            ResumeModelSettings::RestoreFromThread,
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );

        assert_eq!(resume.cwd, Some(remote_cwd.to_string_lossy().to_string()));
        assert_eq!(resume.runtime_workspace_roots, None);
    }

    #[test]
    fn sandbox_mode_preserves_workspace_metadata_at_the_destination() {
        let workspace = tempfile::tempdir().expect("workspace");
        let cwd = workspace.path();
        std::fs::create_dir(cwd.join(".git")).expect("git metadata");
        let profile = PermissionProfile::from_legacy_sandbox_policy_for_cwd(
            &codex_protocol::protocol::SandboxPolicy::new_workspace_write_policy(),
            cwd,
        );
        assert!(permission_profile_is_safely_represented_by_sandbox_mode(
            &profile, cwd
        ));
        let policy = profile
            .file_system_sandbox_policy()
            .with_additional_writable_roots(
                cwd,
                &[AbsolutePathBuf::from_absolute_path(cwd.join(".git"))
                    .expect("absolute metadata")],
            );
        let profile =
            PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Restricted);
        assert!(!permission_profile_is_safely_represented_by_sandbox_mode(
            &profile, cwd
        ));
    }

    #[test]
    fn sandbox_mode_does_not_project_non_cwd_write_roots_for_remote_sessions() {
        let cwd = test_path_buf("/workspace/project").abs();
        let extra_root = test_path_buf("/workspace/cache").abs();
        let permission_profile: PermissionProfile = PermissionProfile::Managed {
            network: NetworkSandboxPolicy::Restricted,
            file_system: ManagedFileSystemPermissions::Restricted {
                entries: vec![
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Special {
                            value: FileSystemSpecialPath::Root,
                        },
                        access: FileSystemAccessMode::Read,
                        missing_path_behavior: None,
                    },
                    FileSystemSandboxEntry {
                        path: extra_root.into(),
                        access: FileSystemAccessMode::Write,
                        missing_path_behavior: None,
                    },
                ],
                glob_scan_max_depth: None,
            },
        };

        assert_eq!(
            sandbox_mode_from_permission_profile(&permission_profile, cwd.as_path()),
            Some(codex_app_server_protocol::SandboxMode::ReadOnly)
        );
        assert!(!permission_profile_is_safely_represented_by_sandbox_mode(
            &permission_profile,
            cwd.as_path(),
        ));
    }

    #[test]
    fn sandbox_mode_projects_cwd_write_for_remote_sessions() {
        let cwd = test_path_buf("/workspace/project").abs();
        let permission_profile: PermissionProfile = PermissionProfile::Managed {
            network: NetworkSandboxPolicy::Restricted,
            file_system: ManagedFileSystemPermissions::Restricted {
                entries: vec![
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Special {
                            value: FileSystemSpecialPath::Root,
                        },
                        access: FileSystemAccessMode::Read,
                        missing_path_behavior: None,
                    },
                    FileSystemSandboxEntry {
                        path: FileSystemPath::Special {
                            value: FileSystemSpecialPath::ProjectRoots { subpath: None },
                        },
                        access: FileSystemAccessMode::Write,
                        missing_path_behavior: None,
                    },
                ],
                glob_scan_max_depth: None,
            },
        };

        assert_eq!(
            sandbox_mode_from_permission_profile(&permission_profile, cwd.as_path()),
            Some(codex_app_server_protocol::SandboxMode::WorkspaceWrite)
        );
    }

    #[tokio::test]
    async fn thread_lifecycle_params_forward_explicit_remote_cwd_override_for_remote_sessions() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let thread_id = ThreadId::new();
        let remote_cwd = PathBuf::from("repo/on/server");
        let expected_sandbox = sandbox_mode_from_permission_profile(
            &config.permissions.effective_permission_profile(),
            config.cwd.as_path(),
        );

        let start = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            &config,
            ThreadParamsMode::Remote,
            Some(remote_cwd.as_path()),
            /*session_start_source*/ None,
        );
        let resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            config.clone(),
            thread_id,
            ThreadParamsMode::Remote,
            Some(remote_cwd.as_path()),
            ResumeModelSettings::Launch {
                model: None,
                effort: None,
            },
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );
        let fork = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            config,
            thread_id,
            ThreadParamsMode::Remote,
            Some(remote_cwd.as_path()),
        );

        assert_eq!(start.cwd.as_deref(), Some("repo/on/server"));
        assert_eq!(resume.cwd.as_deref(), Some("repo/on/server"));
        assert_eq!(fork.cwd.as_deref(), Some("repo/on/server"));
        assert_eq!(start.runtime_workspace_roots, None);
        assert_eq!(resume.runtime_workspace_roots, None);
        assert_eq!(fork.runtime_workspace_roots, None);
        assert_eq!(start.model_provider, None);
        assert_eq!(resume.model_provider, None);
        assert_eq!(fork.model_provider, None);
        assert_eq!(start.sandbox, expected_sandbox);
        assert_eq!(resume.sandbox, None);
        assert_eq!(fork.sandbox, expected_sandbox);
        assert_eq!(start.permissions, None);
        assert_eq!(resume.permissions, None);
        assert_eq!(fork.permissions, None);
        assert_eq!(start.thread_source, Some(ThreadSource::User));
        assert_eq!(fork.thread_source, Some(ThreadSource::User));
    }

    #[tokio::test]
    async fn thread_lifecycle_params_forward_config_overrides_and_service_tier() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&temp_dir).await;
        config.model_reasoning_effort = Some(ReasoningEffort::High);
        config.model_reasoning_summary = Some(ReasoningSummary::Detailed);
        config.model_verbosity = Some(Verbosity::Low);
        config
            .web_search_mode
            .set(WebSearchMode::Disabled)
            .expect("test web search mode should be allowed");
        config.bypass_hook_trust = true;
        config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
        let thread_id = ThreadId::new();

        let start = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            &config,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );
        let resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config.clone(),
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            ResumeModelSettings::Launch {
                model: None,
                effort: Some(serde_json::json!("high")),
            },
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );
        let fork = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config,
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
        );

        let expected_service_tier = Some(Some(ServiceTier::Fast.request_value().to_string()));
        assert_eq!(start.service_tier, expected_service_tier);
        assert_eq!(resume.service_tier, expected_service_tier);
        assert_eq!(fork.service_tier, expected_service_tier);
        let string = |value: &str| serde_json::Value::String(value.to_string());
        let expected_config = HashMap::from([
            ("model_reasoning_effort".to_string(), string("high")),
            ("bypass_hook_trust".to_string(), true.into()),
        ]);
        assert_eq!(start.config, Some(expected_config.clone()));
        assert_eq!(resume.config, Some(expected_config.clone()));
        assert_eq!(fork.config, Some(expected_config));
    }

    #[tokio::test]
    async fn config_overrides_forward_explicit_summary_verbosity_and_web_search() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = home.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".codex"))?;
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "model_reasoning_summary = \"concise\"\nmodel_verbosity = \"low\"\nweb_search = \"disabled\"\npersonality = \"none\"\n[projects.{}]\ntrust_level = \"trusted\"\n",
                toml::Value::String(workspace.to_string_lossy().into_owned()),
            ),
        )?;
        let profile = AbsolutePathBuf::from_absolute_path(home.path().join("work.config.toml"))?;
        std::fs::write(
            &profile,
            "model_reasoning_summary = \"detailed\"\nmodel_verbosity = \"high\"\nweb_search = \"cached\"\n",
        )?;
        for (selected_profile, project, cli, expected) in [
            (false, false, false, [None, None, None]),
            (
                true,
                false,
                false,
                [Some("detailed"), Some("high"), Some("cached")],
            ),
            (
                false,
                false,
                true,
                [Some("auto"), Some("medium"), Some("live")],
            ),
            (
                true,
                false,
                true,
                [Some("auto"), Some("medium"), Some("live")],
            ),
            (true, true, false, [None, None, None]),
            (
                true,
                true,
                true,
                [Some("auto"), Some("medium"), Some("live")],
            ),
        ] {
            std::fs::write(
                workspace.join(".codex/config.toml"),
                if project {
                    "model_reasoning_summary = \"concise\"\nmodel_verbosity = \"low\"\nweb_search = \"disabled\"\n"
                } else {
                    ""
                },
            )?;
            let config = ConfigBuilder::default()
                .codex_home(home.path().to_path_buf())
                .harness_overrides(ConfigOverrides {
                    cwd: Some(workspace.clone()),
                    ..ConfigOverrides::default()
                })
                .loader_overrides(codex_config::LoaderOverrides {
                    user_config_path: selected_profile.then(|| profile.clone()),
                    user_config_profile: selected_profile.then(|| "work".parse().unwrap()),
                    ..codex_config::LoaderOverrides::without_managed_config_for_tests()
                })
                .cli_overrides(if cli {
                    vec![
                        ("model_reasoning_summary".to_string(), "auto".into()),
                        ("model_verbosity".to_string(), "medium".into()),
                        ("web_search".to_string(), "live".into()),
                        ("personality".to_string(), "none".into()),
                    ]
                } else {
                    Vec::new()
                })
                .build()
                .await?;
            let overrides = LaunchOverrides::for_session(&config, ThreadParamsMode::Remote)
                .into_request()
                .unwrap_or_default();
            let resume = thread_resume_params_from_config(
                LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
                config,
                ThreadId::new(),
                ThreadParamsMode::Embedded,
                /*remote_cwd_override*/ None,
                ResumeModelSettings::RestoreFromThread,
                crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
            );
            assert_eq!(
                resume
                    .config
                    .as_ref()
                    .and_then(|config| config.get("web_search")),
                overrides.get("web_search"),
            );
            assert_eq!(
                (
                    ["model_reasoning_summary", "model_verbosity", "web_search"]
                        .map(|key| overrides.get(key).and_then(serde_json::Value::as_str)),
                    overrides
                        .get("personality")
                        .and_then(serde_json::Value::as_str),
                ),
                (expected, cli.then_some("none")),
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn thread_resume_params_can_restore_persisted_model_settings() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&temp_dir).await;
        config.model = Some("configured-model".to_string());
        config.model_provider_id = "configured-provider".to_string();
        config.model_reasoning_effort = Some(ReasoningEffort::Ultra);
        config.model_reasoning_summary = Some(ReasoningSummary::Detailed);

        for (model, effort) in [
            (None, None),
            (Some("launch-model"), None),
            (None, Some("low")),
        ] {
            let settings = if model.is_some() || effort.is_some() {
                ResumeModelSettings::Launch {
                    model: model.map(str::to_owned),
                    effort: effort.map(Into::into),
                }
            } else {
                ResumeModelSettings::RestoreFromThread
            };
            let params = thread_resume_params_from_config(
                LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
                config.clone(),
                ThreadId::new(),
                ThreadParamsMode::Embedded,
                /*remote_cwd_override*/ None,
                settings,
                crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
            );
            assert_eq!(params.model.as_deref(), model);
            assert_eq!(params.model_provider, None);
            assert_eq!(
                params.config,
                effort.map(|effort| HashMap::from([(
                    "model_reasoning_effort".into(),
                    effort.into()
                )]))
            );
        }
    }

    #[tokio::test]
    async fn thread_resume_params_can_rejoin_without_overriding_existing_settings() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let thread_id = ThreadId::new();

        let params = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config,
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            ResumeModelSettings::PreserveExistingThread,
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );

        assert_eq!(
            params,
            ThreadResumeParams {
                thread_id: thread_id.to_string(),
                ..ThreadResumeParams::default()
            }
        );
    }

    #[tokio::test]
    async fn connected_thread_start_preserves_flex_without_catalog_support() -> Result<()> {
        for fast_mode_enabled in [false, true] {
            let codex_home = tempfile::tempdir()?;
            let server_config = build_config(&codex_home).await;
            let mut config = server_config.clone();
            config.model = Some("gpt-5.5".to_string());
            config.service_tier = Some(ServiceTier::Flex.request_value().to_string());
            config
                .features
                .set_enabled(Feature::FastMode, fast_mode_enabled)?;
            let mut app_server =
                crate::start_embedded_app_server_for_picker(&server_config).await?;
            app_server.thread_params_mode = ThreadParamsMode::Remote;
            let mut preset = crate::test_support::TEST_MODEL_PRESETS
                .iter()
                .find(|preset| preset.model == "gpt-5.5")
                .expect("gpt-5.5 test preset")
                .clone();
            preset.service_tiers.clear();
            preset.default_service_tier = None;
            app_server.catalogs.insert(
                /*provider*/ None,
                vec![preset],
                /*definition*/ None,
            );

            let started = app_server.start_thread(&config).await?;

            assert_eq!(
                started.session.service_tier,
                Some(ServiceTier::Flex.request_value().to_string())
            );
            app_server.shutdown().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn persisted_resume_does_not_forward_implicit_service_tier() -> Result<()> {
        let codex_home = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&codex_home).await;
        config.model = Some("gpt-5.5".to_string());
        config.service_tier = None;
        config
            .features
            .enable(Feature::FastMode)
            .expect("enable fast mode");
        let thread_id = ThreadId::from_string(
            &create_fake_rollout(
                codex_home.path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Saved user message",
                Some(config.model_provider_id.as_str()),
                /*git_info*/ None,
            )
            .expect("create source rollout"),
        )?;
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;
        let mut preset = crate::test_support::TEST_MODEL_PRESETS
            .iter()
            .find(|preset| preset.model == "gpt-5.5")
            .expect("gpt-5.5 test preset")
            .clone();
        preset.service_tiers = vec![ModelServiceTier {
            id: ServiceTier::Fast.request_value().to_string(),
            name: "fast".to_string(),
            description: "Fast tier".to_string(),
        }];
        preset.default_service_tier = Some(ServiceTier::Fast.request_value().to_string());
        app_server.catalogs.insert(
            /*provider*/ None,
            vec![preset],
            /*definition*/ None,
        );

        config.service_tier = Some("flex".into());
        let local = crate::test_support::client_settings(&config);
        let forked = app_server
            .fork_thread(&local, config.clone(), thread_id)
            .await?;
        assert_eq!(forked.session.service_tier, None);

        let mut disabled = config.clone();
        disabled.features.disable(Feature::FastMode)?;
        disabled.features.disable(Feature::UltrafastMode)?;
        assert_eq!(
            app_server.request_service_tier(
                Some("default"),
                config.model.as_deref(),
                &disabled,
                &local
            ),
            Some(Some("default".into()))
        );
        let resumed = app_server
            .resume_thread(
                &local,
                config.clone(),
                thread_id,
                ResumeModelSettings::RestoreFromThread,
            )
            .await?;

        assert_eq!(resumed.session.service_tier, None);

        // The same slug has a Fast default only on the newly selected provider.
        let mut parent = config.clone();
        parent.service_tier = None;
        app_server.catalogs = crate::model_catalog::ProviderCatalogs::new(
            Some("other".into()),
            app_server.catalogs.models(&None).to_vec(),
            /*definition*/ None,
        );
        let forked = app_server
            .fork_thread_at(
                &local,
                parent,
                /*parent_permissions*/ None,
                thread_id,
                /*last_turn_id*/ None,
                /*before_turn_id*/ None,
                ForkGoalContinuation::StartIfIdle,
                /*selected_profile*/ None,
            )
            .await?;
        assert_eq!(forked.session.service_tier, None);
        assert_eq!(forked.session.model_provider_id, config.model_provider_id);
        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn side_fork_skips_parent_title_lookup_but_normal_ephemeral_fork_keeps_it() -> Result<()>
    {
        let codex_home = tempfile::tempdir().expect("tempdir");
        let config = build_config(&codex_home).await;
        let source_thread_id = ThreadId::from_string(
            &create_fake_rollout(
                codex_home.path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Saved user message",
                Some(config.model_provider_id.as_str()),
                /*git_info*/ None,
            )
            .expect("create source rollout"),
        )?;
        let local_settings = crate::test_support::client_settings(&config);
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;
        app_server
            .resume_thread(
                &local_settings,
                config.clone(),
                source_thread_id,
                ResumeModelSettings::RestoreFromThread,
            )
            .await?;
        app_server
            .thread_set_name(source_thread_id, "Source thread".to_string())
            .await?;

        let mut ephemeral_config = config;
        ephemeral_config.ephemeral = true;
        let normal_ephemeral_fork = app_server
            .fork_thread(&local_settings, ephemeral_config.clone(), source_thread_id)
            .await?;
        let side_fork = app_server
            .fork_side_thread(
                &local_settings,
                ephemeral_config,
                /*parent_permissions*/ None,
                source_thread_id,
                /*selected_profile*/ None,
                crate::app_server_session::SideChatStorage::Temporary,
            )
            .await?;

        assert_eq!(
            normal_ephemeral_fork.session.fork_parent_title.as_deref(),
            Some("Source thread")
        );
        assert_eq!(side_fork.session.fork_parent_title, None);
        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn ephemeral_paginated_fork_skips_unsupported_history_hydration() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let config = build_config(&codex_home).await;
        let source_thread_id = ThreadId::from_string(
            &create_fake_paginated_rollout(
                codex_home.path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Saved user message",
                Some(config.model_provider_id.as_str()),
                /*git_info*/ None,
            )
            .map_err(|error| {
                color_eyre::eyre::eyre!("failed to create paginated rollout: {error}")
            })?,
        )?;
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;
        let mut ephemeral_config = config;
        ephemeral_config.ephemeral = true;

        let fork = app_server
            .fork_thread(
                &crate::test_support::client_settings(&ephemeral_config),
                ephemeral_config,
                source_thread_id,
            )
            .await?;

        assert_eq!(fork.session.forked_from_id, Some(source_thread_id));
        assert!(fork.turns.is_empty());
        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn side_fork_uses_one_request_for_long_paginated_history() -> Result<()> {
        let codex_home = tempfile::tempdir().expect("tempdir");
        let config = build_config(&codex_home).await;
        let mut local_settings = crate::test_support::client_settings(&config);
        local_settings.tui.terminal_resize_reflow_max_rows = Some(100);
        let filename_ts = "2025-01-05T12-00-00";
        let source_id = create_fake_paginated_rollout(
            codex_home.path(),
            filename_ts,
            "2025-01-05T12:00:00Z",
            "Saved user message",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create long paginated source rollout");
        let source_path =
            app_test_support::rollout_path(codex_home.path(), filename_ts, source_id.as_str());
        let mut contents = std::fs::read_to_string(&source_path)?;
        let rollout_line = |ordinal: usize, payload: serde_json::Value| {
            serde_json::json!({
                "timestamp": "2025-01-05T12:00:00Z",
                "type": "event_msg",
                "payload": payload,
                "ordinal": ordinal,
            })
        };
        let started = rollout_line(
            /*ordinal*/ 3,
            serde_json::json!({
                "type": "task_started",
                "turn_id": "long-history-turn",
                "model_context_window": null,
            }),
        );
        contents.push_str(&format!("{started}\n"));
        for index in 0..256 {
            let item = rollout_line(
                index + 4,
                serde_json::json!({
                    "type": "item_completed",
                    "thread_id": source_id,
                    "turn_id": "long-history-turn",
                    "item": {
                        "type": "UserMessage",
                        "id": format!("long-history-user-{index}"),
                        "content": [{
                            "type": "text",
                            "text": format!("long history message {index}"),
                        }],
                    },
                }),
            );
            contents.push_str(&format!("{item}\n"));
        }
        std::fs::write(source_path, contents)?;

        let source_thread_id = ThreadId::from_string(source_id.as_str())?;
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;
        let resumed = app_server
            .resume_thread(
                &local_settings,
                config.clone(),
                source_thread_id,
                ResumeModelSettings::RestoreFromThread,
            )
            .await?;
        let loaded_items: usize = resumed.turns.iter().map(|turn| turn.items.len()).sum();
        assert!(loaded_items <= HISTORY_ITEM_PAGE_LIMIT as usize);
        assert!(app_server.has_older_history(source_thread_id));

        let mut side_config = config;
        side_config.ephemeral = true;
        let next_request_id = app_server.next_request_id;
        let side = app_server
            .fork_side_thread(
                &local_settings,
                side_config,
                /*parent_permissions*/ None,
                source_thread_id,
                /*selected_profile*/ None,
                crate::app_server_session::SideChatStorage::Temporary,
            )
            .await?;

        assert_eq!(app_server.next_request_id, next_request_id + 1);
        assert_eq!(side.session.forked_from_id, Some(source_thread_id));
        assert_eq!(side.turns, Vec::<Turn>::new());
        assert!(app_server.has_older_history(source_thread_id));
        assert!(
            !app_server
                .history_pagination
                .contains_key(&side.session.thread_id)
        );

        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn thread_fork_params_forward_instruction_overrides() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&temp_dir).await;
        config.base_instructions = Some("Base override.".to_string());
        config.base_instructions_provenance = Some(BaseInstructionsProvenance::Custom);
        config.developer_instructions = Some("Developer override.".to_string());
        let thread_id = ThreadId::new();

        let params = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config.clone(),
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
        );

        assert_eq!(params.base_instructions.as_deref(), Some("Base override."));
        assert_eq!(
            params.developer_instructions.as_deref(),
            Some("Developer override.")
        );

        config.base_instructions_provenance = Some(BaseInstructionsProvenance::Model {
            model: "gpt-5.2".to_string(),
        });
        let params = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Remote),
            config,
            thread_id,
            ThreadParamsMode::Remote,
            /*remote_cwd_override*/ None,
        );

        assert_eq!(params.base_instructions, None);
    }

    #[tokio::test]
    async fn cloud_fork_opens_only_the_child_and_reports_its_id_on_failure() {
        use codex_app_server_client::CloudOperation;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut app_server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );
        let parent = ThreadId::new();
        let settings = crate::test_support::client_settings(&config);
        let (invalid, ()) = tokio::join!(
            app_server.fork_thread(&settings, config.clone(), parent),
            async {
                let fork = commands.recv().await.unwrap();
                let alias = parent.to_string().replace('-', "");
                fork.response.send(Ok(Ok(alias.into()))).unwrap();
            }
        );
        assert!(invalid.unwrap_err().to_string().contains("invalid fork ID"));
        let child = "019b7d6d-65cc-75b5-bf5b-74f249456a23";
        let worker = tokio::spawn(async move {
            let fork = commands.recv().await.unwrap();
            assert!(matches!(fork.operation,
                CloudOperation::ForkThread { thread_id, last_turn_id: None } if thread_id == parent.to_string()));
            fork.response.send(Ok(Ok(child.into()))).unwrap();
            let prepare = commands.recv().await.unwrap();
            let CloudOperation::PrepareThreadResume { params, .. } = prepare.operation else {
                panic!("expected provisional attachment");
            };
            assert_eq!(
                *params,
                ThreadResumeParams {
                    thread_id: child.to_string(),
                    exclude_turns: true,
                    ..Default::default()
                }
            );
            let offline = std::io::Error::other("offline");
            prepare.response.send(Err(offline)).unwrap();
        });
        let error = app_server
            .fork_thread_with_permission_mode(
                &settings,
                config,
                parent,
                ForkPermissionMode::Launch(Default::default()),
            )
            .await
            .expect_err("the attachment failed");
        worker.await.unwrap();
        let message = error.to_string();
        insta::assert_snapshot!(message.lines().next().unwrap(),
            @"Fork created. To open it, run codex --cloud resume 019b7d6d-65cc-75b5-bf5b-74f249456a23.");
        assert!(message.contains("offline"));
    }

    #[tokio::test]
    async fn side_fork_excludes_turns_without_clearing_regular_ephemeral_fork() -> Result<()> {
        let codex_home = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&codex_home).await;
        config.ephemeral = true;
        let thread_id = ThreadId::from_string(
            &create_fake_rollout(
                codex_home.path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Saved user message",
                Some(config.model_provider_id.as_str()),
                /*git_info*/ None,
            )
            .expect("create rollout"),
        )?;
        let local_settings = crate::test_support::client_settings(&config);
        let mut app_server = crate::start_embedded_app_server_for_picker(&config).await?;

        let regular = app_server
            .fork_thread(&local_settings, config.clone(), thread_id)
            .await?;
        let side = app_server
            .fork_side_thread(
                &local_settings,
                config,
                /*parent_permissions*/ None,
                thread_id,
                /*selected_profile*/ None,
                crate::app_server_session::SideChatStorage::Temporary,
            )
            .await?;

        assert_eq!(regular.turns.len(), 1);
        assert!(matches!(
            regular.turns[0].items.as_slice(),
            [codex_app_server_protocol::ThreadItem { payload: codex_app_server_protocol::ThreadItemPayload::UserMessage { content, .. }, .. }]
                if content == &[UserInput::Text {
                    text: "Saved user message".to_string(),
                    text_elements: Vec::new(),
                }]
        ));
        assert_eq!(side.turns, Vec::<Turn>::new());
        app_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn terminal_visualization_instructions_are_gated_for_all_tui_thread_flows() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mut config = build_config(&temp_dir).await;
        config.developer_instructions = Some("Developer override.".to_string());
        let thread_id = ThreadId::new();

        let control_start = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            &config,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );
        let control_resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config.clone(),
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            ResumeModelSettings::Launch {
                model: None,
                effort: None,
            },
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );
        let control_fork = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config.clone(),
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
        );

        assert_eq!(control_start.developer_instructions, None);
        assert_eq!(control_resume.developer_instructions, None);
        assert_eq!(
            control_fork.developer_instructions.as_deref(),
            Some("Developer override.")
        );

        let _ = config
            .features
            .enable(Feature::TerminalVisualizationInstructions);
        let treatment_start = thread_start_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            &config,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            /*session_start_source*/ None,
        );
        let treatment_resume = thread_resume_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config.clone(),
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
            ResumeModelSettings::Launch {
                model: None,
                effort: None,
            },
            crate::resume_permissions::ResumePermissions::CURRENT_CONFIG,
        );
        let treatment_fork = thread_fork_params_from_config(
            LaunchOverrides::for_session(&config, ThreadParamsMode::Embedded),
            config,
            thread_id,
            ThreadParamsMode::Embedded,
            /*remote_cwd_override*/ None,
        );
        let expected = format!(
            "Developer override.\n\n{}",
            crate::terminal_visualization_instructions::TERMINAL_VISUALIZATION_INSTRUCTIONS
        );

        assert_eq!(
            treatment_start.developer_instructions.as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            treatment_resume.developer_instructions.as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            treatment_fork.developer_instructions.as_deref(),
            Some(expected.as_str())
        );
    }

    #[tokio::test]
    async fn resume_response_restores_turns_from_thread_items() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let thread_id = ThreadId::new();
        let forked_from_id = ThreadId::new();
        let read_only_profile = PermissionProfile::read_only();
        let mut response = ThreadResumeResponse {
            disabled_plugin_ids: Vec::new(),
            thread: codex_app_server_protocol::Thread {
                originator: None,
                environments: Some(vec![codex_app_server_protocol::ThreadEnvironment {
                    environment_id: "remote".into(),
                    cwd: LegacyAppPathString::from_string("/executor/work"),
                    runtime_workspace_roots: Vec::new(),
                }]),
                id: thread_id.to_string(),
                extra: None,
                session_id: ThreadId::new().to_string(),
                forked_from_id: Some(forked_from_id.to_string()),
                attached_to_thread_id: None,
                parent_thread_id: None,
                preview: "hello".to_string(),
                ephemeral: false,
                section: None,
                section_entered_at: None,
                project_id: None,
                daybreak_enabled: None,
                daybreak_program_propagation_enrolled: None,
                history_mode: Default::default(),
                model_provider: "openai".to_string(),
                model: None,
                reasoning_effort: None,
                created_at: 1,
                updated_at: 2,
                recency_at: Some(2),
                status: ThreadStatus::Idle,
                path: None,
                cwd: test_path_buf("/tmp/project").abs().into(),
                cli_version: "0.0.0".to_string(),
                source: codex_app_server_protocol::SessionSource::Cli,
                can_accept_direct_input: None,
                thread_source: None,
                agent_nickname: None,
                agent_role: None,
                git_info: None,
                name: None,
                turns: vec![Turn {
                    id: "turn-1".to_string(),
                    client_turn_id: None,
                    root_turn_id: None,
                    items_view: codex_app_server_protocol::TurnItemsView::Full,
                    items: vec![
                        ThreadItem::untimed(
                            codex_app_server_protocol::ThreadItemPayload::UserMessage {
                                id: "user-1".to_string(),
                                client_id: None,
                                content: vec![codex_app_server_protocol::UserInput::Text {
                                    text: "hello from history".to_string(),
                                    text_elements: Vec::new(),
                                }],
                            },
                        ),
                        ThreadItem::untimed(
                            codex_app_server_protocol::ThreadItemPayload::EnteredReviewMode {
                                id: "review-1".to_string(),
                                review: "current changes".to_string(),
                            },
                        ),
                        ThreadItem::untimed(
                            codex_app_server_protocol::ThreadItemPayload::AgentMessage {
                                file_environment: None,
                                moderation: None,
                                id: "assistant-1".to_string(),
                                text: "assistant reply".to_string(),
                                phase: None,
                                memory_citation: None,
                                delivery: None,
                                questions: None,
                                intelligent_ui: None,
                            },
                        ),
                    ],
                    status: TurnStatus::InProgress,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                }],
            },
            model: "gpt-5.5".to_string(),
            model_provider: "openai".to_string(),
            service_tier: None,
            cwd: test_path_buf("/tmp/project").abs().into(),
            runtime_workspace_roots: vec![
                test_path_buf("/tmp/project").abs().into(),
                test_path_buf("/tmp/project/extra").abs().into(),
            ],
            instruction_sources: vec![LegacyAppPathString::from_abs_path(
                &test_path_buf("/tmp/project/AGENTS.md").abs(),
            )],
            approval_policy: codex_app_server_protocol::AskForApproval::Never,
            approvals_reviewer: codex_app_server_protocol::ApprovalsReviewer::User,
            sandbox: read_only_profile
                .to_legacy_sandbox_policy(test_path_buf("/tmp/project").as_path())
                .expect("read-only profile must be legacy-compatible")
                .into(),
            active_permission_profile: None,
            reasoning_effort: None,
            collaboration_mode: Some(codex_protocol::config_types::CollaborationMode {
                mode: codex_protocol::config_types::ModeKind::Plan,
                settings: codex_protocol::config_types::Settings {
                    model: "gpt-5.5".to_string(),
                    reasoning_effort: None,
                    developer_instructions: Some("Keep planning".to_string()),
                },
            }),
            multi_agent_mode: Default::default(),
            initial_turns_page: None,
            turns_backwards_cursor: None,
            items_backwards_cursor: None,
            items_revision: None,
        };

        let started = started_thread_from_resume_response(
            response.clone(),
            &crate::test_support::client_settings(&config),
            ThreadSettingsOwner::Client,
            /*cwd_convention*/ None,
        )
        .await
        .expect("resume response should map");
        assert_eq!(started.session.forked_from_id, Some(forked_from_id));
        assert_eq!(
            started.session.runtime_workspace_roots,
            response
                .runtime_workspace_roots
                .clone()
                .into_iter()
                .map(PathUri::try_from)
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        );
        assert_eq!(
            started.session.instruction_source_paths,
            response.instruction_source_path_uris()
        );
        assert_eq!(started.session.permission_profile, read_only_profile);
        let mut interrupted = response.thread.turns[0].clone();
        interrupted.status = TurnStatus::Interrupted;
        assert_eq!(started.turns, vec![interrupted]);
        assert!(!started.blocks_direct_input);

        // The first prompt after resume must preserve the server's restored mode.
        let (mut chat, _sender, _events, mut commands) =
            crate::chatwidget::tests::helpers::make_chatwidget_manual_with_sender().await;
        chat.handle_thread_session(started.session);
        chat.replay_thread_turns(
            started.turns,
            crate::chatwidget::ReplayKind::ResumeInitialMessages,
        );
        insta::assert_snapshot!(
            "resumed_plan_mode",
            crate::chatwidget::tests::helpers::normalize_snapshot_paths(
                crate::chatwidget::tests::helpers::render_bottom_popup(&chat, /*width*/ 40),
            )
        );
        chat.handle_paste("Continue planning".to_string());
        chat.handle_key_event(crossterm::event::KeyCode::Enter.into());
        let submitted_mode = std::iter::from_fn(|| commands.try_recv().ok()).find_map(|command| {
            if let crate::app_command::AppCommand::UserTurn {
                collaboration_mode, ..
            } = command
            {
                Some(collaboration_mode)
            } else {
                None
            }
        });
        assert_eq!(submitted_mode, Some(response.collaboration_mode.clone()));

        let embedded_config = ConfigBuilder::default()
            .codex_home(temp_dir.path().join("embedded-codex-home"))
            .harness_overrides(ConfigOverrides {
                default_permissions: Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string()),
                ..ConfigOverrides::default()
            })
            .build()
            .await
            .expect("config should build");
        response.thread.status = ThreadStatus::Active {
            active_flags: Vec::new(),
        };
        let mut multi = response.clone();
        multi
            .thread
            .environments
            .as_mut()
            .expect("remote environment")
            .push(codex_app_server_protocol::ThreadEnvironment {
                environment_id: "local".into(),
                cwd: response.cwd.clone(),
                runtime_workspace_roots: vec![response.cwd.clone()],
            });
        multi.runtime_workspace_roots.clear();
        let started = started_thread_from_resume_response(
            multi,
            &crate::test_support::client_settings(&embedded_config),
            ThreadSettingsOwner::Client,
            /*cwd_convention*/ None,
        )
        .await
        .expect("embedded resume response should map");
        assert_eq!(started.turns, response.thread.turns);
        assert_eq!(started.session.permission_profile, read_only_profile);
        assert_eq!(
            started.session.runtime_workspace_roots,
            [started.session.cwd]
        );

        let mut thread = response.thread.clone();
        let mut empty_roots_response = response.clone();
        empty_roots_response.runtime_workspace_roots = Vec::new();
        let server_cwd = r"/\repo";
        empty_roots_response.cwd = LegacyAppPathString::from_string(server_cwd);
        let started = started_thread_from_resume_response(
            empty_roots_response,
            &crate::test_support::client_settings(&config),
            ThreadSettingsOwner::Client,
            Some(PathConvention::Posix),
        )
        .await
        .expect("resume response should map");
        assert_eq!(started.session.runtime_workspace_roots, Vec::new());
        assert_eq!(
            started.session.cwd.infer_path_convention(),
            Some(PathConvention::Posix)
        );
        assert_eq!(
            started.session.cwd.inferred_native_path_string(),
            server_cwd
        );

        // Cloud can filter every item in its newest page while older prompts remain.
        thread.history_mode = ThreadHistoryMode::Paginated;
        thread.status = ThreadStatus::Idle;
        let mut turn = thread.turns.pop().unwrap();
        let prompt = turn.items.remove(0);
        turn.items.clear();
        turn.items_view = codex_app_server_protocol::TurnItemsView::NotLoaded;
        let (client, mut commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let mut server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            ThreadParamsMode::Cloud,
        );
        let worker = tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                let codex_app_server_client::CloudOperation::Request(request) = command.operation
                else {
                    panic!("expected history request");
                };
                let reply = match *request {
                    ClientRequest::ThreadTurnsList { .. } => json!({"data": [turn]}),
                    ClientRequest::ThreadItemsList { params, .. } if params.cursor.is_none() => {
                        json!({"data": [], "nextCursor": "older"})
                    }
                    ClientRequest::ThreadItemsList { params, .. }
                        if params.cursor == Some(ThreadItemsListCursor::Opaque("older".into())) =>
                    {
                        assert_eq!(params.limit, Some(HISTORY_ITEM_PAGE_LIMIT));
                        json!({"data": [{"turnId": turn.id, "item": prompt}], "nextCursor": "oldest"})
                    }
                    request => panic!("unexpected history request: {request:?}"),
                };
                command.response.send(Ok(Ok(reply))).unwrap();
            }
        });
        let mut settings = crate::test_support::client_settings(&config);
        settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
        settings.tui.terminal_resize_reflow_max_rows = Some(1);
        server
            .hydrate_initial_thread_history(
                &mut thread,
                /*turn_cursor*/ None,
                /*item_cursor*/ None,
                Some(&config),
                Some(&settings),
                HistoryHydrationScope::Initial,
            )
            .await
            .expect("Cloud history should load past a hidden page");
        // Activation was idle, but the unanchored Cloud page includes a live turn.
        response.thread = thread.clone();
        response.sandbox = codex_app_server_protocol::SandboxPolicy::WorkspaceWrite {
            writable_roots: response.runtime_workspace_roots.clone(),
            network_access: true,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: false,
        };
        let profile = response.sandbox.permission_profile_template().unwrap();
        let started = started_thread_from_resume_response(
            response,
            &settings,
            ThreadSettingsOwner::Server,
            /*cwd_convention*/ None,
        )
        .await
        .unwrap();
        let session = started.session;
        assert_eq!(session.permission_profile, profile);
        assert_eq!(session.confirmed_permissions.unwrap().profile, profile);
        assert_eq!(started.turns, thread.turns);
        let cells = crate::thread_transcript::thread_to_transcript_cells(
            thread,
            crate::thread_transcript::RawReasoningVisibility::Hidden,
            /*config*/ None,
        );
        let lines = cells[0].display_lines(/*width*/ 80);
        insta::assert_snapshot!(lines.get(1).map(ToString::to_string).unwrap_or_default(), @"› hello from history");
        let next = server.begin_older_history_page(thread_id);
        assert_eq!(next.as_deref(), Some("oldest"));
        drop(server);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn session_configured_populates_history_metadata() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let thread_id = ThreadId::new();

        let history_config =
            codex_message_history::HistoryConfig::new(config.codex_home.clone(), &config.history);

        codex_message_history::append_entry("older", &thread_id, &history_config)
            .await
            .expect("history append should succeed");
        codex_message_history::append_entry("newer", &thread_id, &history_config)
            .await
            .expect("history append should succeed");

        let session = thread_session_state_from_thread_response(
            &thread_id.to_string(),
            /*environments*/ None,
            /*forked_from_id*/ None,
            Some("restore".to_string()),
            /*rollout_path*/ None,
            "gpt-5.4".to_string(),
            "openai".to_string(),
            /*service_tier*/ None,
            AskForApproval::Never,
            codex_protocol::config_types::ApprovalsReviewer::User,
            PermissionProfile::read_only(),
            /*confirmed_profile*/ None,
            /*active_permission_profile*/ None,
            test_path_buf("/tmp/project").abs().into(),
            Vec::new(),
            Vec::new(),
            /*reasoning_effort*/ None,
            &crate::test_support::client_settings(&config),
        )
        .await
        .expect("session should map");

        assert_eq!(session.confirmed_permissions, None);
        let metadata = session
            .message_history
            .expect("session should include message-history metadata");
        assert_ne!(metadata.log_id, 0);
        assert_eq!(metadata.entry_count, 2);
    }

    #[tokio::test]
    async fn session_configured_preserves_fork_source_thread_id() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config = build_config(&temp_dir).await;
        let thread_id = ThreadId::new();
        let forked_from_id = ThreadId::new();

        let session = thread_session_state_from_thread_response(
            &thread_id.to_string(),
            /*environments*/ None,
            Some(forked_from_id.to_string()),
            Some("restore".to_string()),
            /*rollout_path*/ None,
            "gpt-5.4".to_string(),
            "openai".to_string(),
            /*service_tier*/ None,
            AskForApproval::Never,
            codex_protocol::config_types::ApprovalsReviewer::User,
            PermissionProfile::read_only(),
            Some(PermissionProfile::Disabled),
            /*active_permission_profile*/ None,
            test_path_buf("/tmp/project").abs().into(),
            Vec::new(),
            Vec::new(),
            /*reasoning_effort*/ None,
            &crate::test_support::client_settings(&config),
        )
        .await
        .expect("session should map");

        assert_eq!(session.forked_from_id, Some(forked_from_id));
        assert_eq!(
            session.confirmed_permissions.unwrap().profile,
            PermissionProfile::Disabled
        );
        assert_eq!(session.permission_profile, PermissionProfile::read_only());
    }

    #[test]
    fn status_account_display_from_auth_mode_uses_remapped_plan_labels() {
        let business = status_account_display_from_auth_mode(
            Some(AuthMode::Chatgpt),
            Some(codex_protocol::account::PlanType::EnterpriseCbpUsageBased),
        );
        assert!(matches!(
            business,
            Some(StatusAccountDisplay::ChatGpt {
                email: None,
                plan: Some(ref plan),
                ..
            }) if plan == "Enterprise"
        ));

        let team = status_account_display_from_auth_mode(
            Some(AuthMode::Chatgpt),
            Some(codex_protocol::account::PlanType::SelfServeBusinessUsageBased),
        );
        assert!(matches!(
            team,
            Some(StatusAccountDisplay::ChatGpt {
                email: None,
                plan: Some(ref plan),
                ..
            }) if plan == "Business"
        ));

        let business_prolite = status_account_display_from_auth_mode(
            Some(AuthMode::Chatgpt),
            Some(codex_protocol::account::PlanType::SelfServeBusinessProLite),
        );
        assert!(matches!(
            business_prolite,
            Some(StatusAccountDisplay::ChatGpt {
                email: None,
                plan: Some(ref plan),
                ..
            }) if plan == "Business Premium"
        ));
    }
}
