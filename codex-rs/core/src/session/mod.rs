pub(crate) mod startup;

use crate::McpRefreshReason;
use crate::PromptCacheKey;
use crate::WithTurnExtensionData;
use crate::runtime_auth::RuntimeAuthSlot;
use crate::state::ActiveTurn;
use codex_login::AuthOwner;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::RestrictRootCapabilities;
use crate::agent::AgentStatus;
use crate::agent::agent_status_from_event;
use crate::agent::api::AgentConfigUpdate;
use crate::agent::api::AgentTurnOutcome;
use crate::agent::control::AgentControlInit;
use crate::agent::status::is_final;
use crate::agents_md_manager::SessionInstructions;
use crate::attestation::AttestationProvider;
use crate::compact;
use crate::compact::CompactedHistoryMetadata;
use crate::config::ManagedFeatures;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::context::GuardianPolicy;
use crate::context::ManagedDeveloperInstructions;
use crate::context::ModelSwitchInstructions;
use crate::context::MultiAgentRoleInstructions;
use crate::context::NetworkRuleSaved;
use crate::context::RecommendedPluginsInstructions;
use crate::context::TokenBudgetContext;
use crate::context::world_state::Placement;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::context::world_state::WorldStateUpdate;
use crate::context::world_state::split_prefix_updates;
use crate::current_time::TimeProvider;
use crate::environment_selection::EnvironmentStatusMode;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::exec_policy::BANNED_PREFIX_SUGGESTIONS;
use crate::exec_policy::ExecPolicyManager;
use crate::exec_policy::default_policy_path;
use crate::image_preparation::ImagePreparationMode;
use crate::image_preparation::ImageResizeNoticeMode;
use crate::image_preparation::prepare_response_items as prepare_image_response_items;
use crate::parse_turn_item;
use crate::realtime_conversation::RealtimeConversationManager;
use crate::realtime_history::RealtimeEventOrder;
use crate::session::step_context::StepContext;
use crate::session::step_settings::ResolvedStepSettings;
use crate::session::step_settings::StepSettings;
use crate::session::turn_context::TurnEnvironment;
use crate::shell_snapshot::SnapshotCredentialBrokerState;
use crate::stream_events_utils::mark_thread_memory_mode_polluted_if_external_context;
use crate::turn_metadata::TurnMetadataState;
use crate::turn_timing::now_unix_timestamp_ms;
use async_channel::Receiver;
use async_channel::Sender;
use chrono::DateTime;
use chrono::Local;
use chrono::Utc;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::ImagePreparationFact;
use codex_analytics::ImagePreparationMetadata;
use codex_analytics::IncompleteReason;
use codex_analytics::SubAgentThreadStartedInput;
use codex_analytics::ThreadInitializationMode;
use codex_analytics::TurnCodexErrorFact;
use codex_async_utils::OrCancelExt;
use codex_attachment_store::AttachmentStore;
use codex_attachment_store::InlineAttachmentStore;
use codex_connectors::connector_runtime_context_key;
use codex_context_fragments::RenderedFragment;
use codex_environment_id::EnvironmentNames;
use codex_exec_server::EnvironmentManager;
use codex_execpolicy::prefix_rule_migration;
use codex_extension_api::AgentMessageRenderer;
use codex_extension_api::ConversationHistorySnapshot;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::PromptSlot;
use codex_extension_api::TurnContextContributionInput;
use codex_features::FEATURES;
use codex_features::Feature;
use codex_features::Features;
use codex_features::unstable_features_warning_event;
use codex_history::HistoryInitialization;
use codex_history::RolloutEventMetadata;
use codex_history::RolloutItem;
use codex_hooks::Hooks;
use codex_hooks::HooksConfig;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::auth_env_telemetry::collect_auth_env_telemetry;
use codex_mcp::McpResourceClient;
use codex_mcp::McpRuntime;
use codex_mcp::McpRuntimeContext;
use codex_mcp::McpRuntimeInput;
use codex_mcp::McpToolStartup;
use codex_models_manager::manager::ModelsManager;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkProxyAuditMetadata;
use codex_network_proxy::normalize_host;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_otel::current_span_trace_id;
use codex_otel::current_span_w3c_trace_context;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_prompts::ResolvedModelMessages;
use codex_prompts::render_model_instructions;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::approvals::ExecPolicyAmendment;
use codex_protocol::approvals::NetworkPolicyAmendment;
use codex_protocol::approvals::NetworkPolicyRuleAction;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::dynamic_tools::DynamicToolCallResult;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::items::EnteredReviewModeItem;
use codex_protocol::items::MessageFileEnvironment;
use codex_protocol::items::ModelInvocationContext;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ContentItemNamespace;
use codex_protocol::models::ImageReference;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::SandboxEnforcement;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSandboxPolicyContext;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::HasLegacyEvent;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::PrivateSessionEvent;
use codex_protocol::protocol::PrivateSessionEventPayload;
use codex_protocol::protocol::RawResponseItemEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SpawnServiceTierOverride;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::protocol::WorldStateItem;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_rmcp_client::ElicitationResponse;
use codex_rollout::state_db;
use codex_rollout_trace::CompactionTraceContext;
use codex_rollout_trace::ThreadStartedTraceMetadata;
use codex_rollout_trace::ThreadTraceContext;
use codex_sandboxing::SandboxType;
use codex_sandboxing::managed_proxy_routing_for_windows_sandbox;
use codex_sandboxing::policy_transforms::intersect_permission_profiles_with_context;
use codex_shell_command::parse_command::parse_command;
use codex_state::SessionModelIdMapping;
use codex_terminal_detection::user_agent;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::InheritedHistoryVisibility;
use codex_thread_store::LiveThread;
use codex_thread_store::LiveThreadInitGuard;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::PersistContext;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreCreatePreparation;
use codex_thread_store::ThreadStoreResumePreparation;
use codex_utils_audio::prepare_response_items as prepare_audio_response_items;
use codex_utils_git_discovery::GitRootDiscovery;
use codex_utils_output_truncation::with_serialization_allowance;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use futures::future::Shared;
use futures::prelude::*;
use rmcp::model::RequestId;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;
use tokio::sync::RwLock;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toml::Value as TomlValue;
use tracing::Instrument;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::info_span;
use tracing::instrument;
use tracing::warn;
use uuid::Uuid;

use crate::client::ModelClient;
use crate::codex_thread::CodexThreadSettingsOverrides;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::config::ConstraintResult;
use crate::config::PermissionProfileSnapshot;
use crate::config::PermissionProfileState;
use crate::config::StartedNetworkProxy;
use crate::config::resolve_web_search_mode_for_turn;
use crate::context_manager::ContextManager;
use crate::context_manager::HistoryReplacement;
use crate::context_manager::rejected_audio::RejectedAudioFileIds;
use crate::thread_rollout_truncation::initial_history_has_prior_user_turns;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerSource;
use codex_config::types::McpServerConfig;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::ResponseIncompleteError;
use codex_protocol::error::Result as CodexResult;
#[cfg(test)]
use codex_protocol::exec_output::StreamOutput;

pub(crate) mod async_compaction;
mod audio_transcript_capture;
pub(crate) mod file_audio;
pub(crate) use file_audio::FileAudioDurations;

mod approved_plan;
mod code_mode_warning;
mod compaction_replacement;
mod config_refresh;
pub(crate) mod context_window;
mod daemon_recovery;
mod environment;
mod environment_attach;
mod executor_discovery;
pub(crate) use executor_discovery::ExecutorDiscoveryPrewarm;
pub(crate) use executor_discovery::SkipExecutorCapabilityDiscovery;
mod extension_interruption;
pub(crate) mod extension_metrics;
mod guardian_checkpoint;
mod handlers;
pub(crate) mod inject;
mod reasoning_effort;
pub(crate) mod submission;
pub(crate) use reasoning_effort::RequestEffortUsage;
pub(crate) use submission::Submission;
use submission::SubmissionOp;
mod cloud_plugins;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the sampling loop lands separately")
)]
pub(crate) mod cyber_fallback;
mod input_origin;
mod input_queue;
mod mcp;
mod mcp_prewarm;
mod mcp_refresh;
mod mcp_runtime;
mod model_catalog_settings;
mod model_id_mapping;
pub(crate) mod multi_agents;
mod plugin_selection;
pub(crate) mod prompts;
mod realtime_handoff;
mod realtime_history;
mod retained_context;
mod review;
mod rollout_budget;
mod rollout_reconstruction;
mod sampling_interrupt;
mod worker_stop;
pub(crate) use sampling_interrupt::SamplingInterrupt;
pub(crate) mod command_approval;
#[allow(clippy::module_inception)]
pub(crate) mod session;
pub(crate) mod startup_prewarm;
mod step_activation;
pub(crate) mod step_context;
pub(crate) mod step_settings;
mod thread_settings;
pub(crate) mod time_reminder;
mod token_budget;
pub(crate) mod turn;
pub(crate) mod turn_context;
mod turn_input;
pub(crate) mod turn_recording;
mod turn_suspension;
mod world_state;
use self::code_mode_warning::unsupported_code_mode_warning;
use self::compaction_replacement::CompactedHistoryReplacement;
pub(crate) use self::compaction_replacement::PrefixCompactionInstallation;
pub(crate) use self::environment::ThreadEnvironmentDefaults;
use self::handlers::StandaloneCompaction;
#[cfg(test)]
use self::handlers::submission_dispatch_span;
use self::handlers::submission_loop;
pub(crate) use self::input_origin::InputOrigin;
pub(crate) use self::input_queue::InputQueueActivity;
pub(crate) use self::input_queue::InputQueueEntry;
pub(crate) use self::input_queue::SubmittedAdditionalContext;
pub(crate) use self::input_queue::TurnInput;
pub(crate) use self::input_queue::TurnInputQueue;
pub(crate) use self::input_queue::UserInputMetadata;
use self::retained_context::AcceptedUserInputResponse;
use self::retained_context::PendingUserInput;
use self::review::spawn_review_thread;
use self::session::AppServerClientMetadata;
use self::session::Session;
use self::session::SessionConfiguration;
use self::session::SessionSettingsCommit;
pub(crate) use self::session::SessionSettingsUpdate;
pub(crate) use self::step_activation::LiveTurn;
pub(crate) use self::step_activation::ProposedSettings;
pub(crate) use self::step_activation::SettingsDestination;
pub(crate) use self::step_activation::SettingsOutcome;
pub use self::step_activation::ThreadSettingsPersistence;
pub(crate) use self::step_activation::await_settings_host;
#[cfg(test)]
use self::turn::AssistantMessageStreamParsers;
use self::turn::PreparedToolRecommendations;
use self::turn::RealtimeEventText;
#[cfg(test)]
use self::turn::collect_explicit_app_ids_from_skill_items;
use self::turn::realtime_text_for_event;
use self::turn_context::TurnContext;
#[cfg(test)]
mod rollout_reconstruction_tests;

use self::prompts::PendingRequestPermissions;
use crate::exec_policy::ExecPolicyUpdateError;
use crate::guardian::GuardianReviewSessionManager;
use crate::mcp::McpEnvironmentScope;
use crate::mcp::McpManager;
use crate::mcp::McpThreadIdentity;
use crate::rollout::map_session_init_error;
use crate::session::startup_prewarm::SessionStartupPrewarmHandle;
use crate::shell;
use crate::state::AutoCompactWindowIds;
use crate::state::PendingApproval;
use crate::state::ReasoningEffortPin;
use crate::state::SessionServices;
use crate::state::SessionState;
use crate::state::TurnKind;
#[cfg(test)]
use crate::stream_events_utils::HandleOutputCtx;
#[cfg(test)]
use crate::stream_events_utils::handle_output_item_done;
use crate::tools::ApprovalContext;
use crate::tools::handlers::PreparedPermissionRequest;
use crate::tools::network_approval::NetworkApprovalService;
use crate::tools::network_approval::build_blocked_request_observer;
use crate::tools::network_approval::build_network_policy_decider;
#[cfg(test)]
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolSuggestCandidates;
use crate::tools::sandboxing::ApprovalStore;
use crate::tools::spec_plan::tool_suggest_enabled;
use crate::turn_timing::TurnTimingState;
use crate::turn_timing::record_turn_ttfm_metric;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::windows_sandbox::WindowsSandboxLevelExt;
use crate::windows_sandbox::local_binding_policy_for_sandbox;
use codex_context_fragments::AnnotatedContent;
use codex_core_plugins::PluginCommandAttribution;
use codex_core_plugins::PluginsManager;
use codex_git_utils::get_git_repo_root;
use codex_history::CodexHarnessMetadata;
use codex_history::CompactedItem;
use codex_history::CompactionResumeMetadata;
use codex_history::DynamicToolsSnapshot;
use codex_history::InitialHistory;
pub(crate) use codex_history::PreviousTurnSettings;
use codex_history::ResponseItemEnvelope;
use codex_mcp::McpConfig;
use codex_mcp::effective_mcp_servers;
use codex_otel::SessionTelemetry;
use codex_otel::THREAD_STARTED_METRIC;
use codex_otel::TelemetryAuthMode;
use codex_protocol::ContextWindowId;
use codex_protocol::ResponseItemId;
use codex_protocol::approvals::ExecApprovalKind;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Settings;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::mcp::OPENAI_STANDARD_FORM_INPUT_EXTENSION_ID;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::DeprecationNoticeEvent;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::ModelRerouteEvent;
use codex_protocol::protocol::ModelRerouteReason;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::ModelVerificationEvent;
use codex_protocol::protocol::NetworkApprovalContext;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RawResponseCompletedEvent;
use codex_protocol::protocol::RequestUserInputEvent;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionNetworkProxyRuntime;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TokenUsageRecord;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::turn_input::TurnInputMode;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::HostSkillsService;
use codex_tools::ToolName;
use codex_user_input::LocalImagePreparation;
use codex_user_input::ResolvedUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
#[cfg(test)]
use codex_utils_stream_parser::ProposedPlanSegment;

/// Whether reported usage updates the installed context baseline or only spending.
#[derive(Clone, Copy)]
pub(crate) enum TokenUsageContext {
    Sampling {
        includes_reasoning: bool,
        /// Input history length before the response, including requests with no output items.
        input_item_count: usize,
    },
    SpendingOnly,
}

/// Which active turn can service a network approval.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NetworkApprovalTurn {
    Originating,
    AnyActive,
}

enum HistorySource<'a> {
    Internal,
    /// Client messages have already passed the fallible user-audio check.
    Client,
    Tool(&'a CancellationToken),
}

enum DurableRecord<'a> {
    RealtimeHandoff(&'a crate::realtime_history::handoff::PreparedRealtimeInput),
    RealtimeChunk,
}

/// Queue and lifecycle endpoints for a running [`Session`].
///
/// Runtime state lives on `Session`; keeping these endpoints separate lets all
/// submission senders be dropped to terminate the session loop. The shared
/// completion future observes that shutdown.
#[derive(Clone)]
pub(crate) struct SessionIo {
    // The bounded channel reserves all its slots at session startup.
    // Boxing reserves only a pointer for the payload in each slot and
    // allocates the full submission when there is one to send.
    pub(crate) tx_sub: Sender<Box<Submission>>,
    pub(crate) rx_event: Receiver<Event>,
    // Last known status of the agent.
    pub(crate) agent_status: watch::Receiver<AgentStatus>,
    // Shared future for the background submission loop completion so multiple
    // callers can wait for shutdown.
    pub(crate) session_loop_termination: SessionLoopTermination,
}

pub(crate) type SessionLoopTermination = Shared<BoxFuture<'static, ()>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GitEnrichmentPolicy {
    Fresh,
    Skip,
}

/// Controls which fork history belongs in the newly created thread's own rollout.
pub(crate) enum ForkPersistence {
    Copied,
    /// The spawn caller owns the durability barrier before acknowledging the child.
    CopiedDeferred,
    Referenced {
        history_base: Option<HistoryPosition>,
        last_inherited_turn_id: Option<String>,
        inherited_item_count: usize,
        inherited_history_visibility: InheritedHistoryVisibility,
    },
}

/// Normal appends keep this generation; compaction and rollback start a new one.
#[derive(Clone)]
pub(crate) struct CompactionPrefix {
    pub(crate) generation: u64,
    pub(crate) len: usize,
    pub(crate) auth_owner: Option<AuthOwner>,
}

/// Collect note contents asynchronously, then render the hint with the installed window ID.
pub(crate) struct PreparedInitialContext {
    prefix: Vec<ResponseItem>,
    items: Vec<ResponseItem>,
    window_hint: Option<PreparedWindowHint>,
}

struct PreparedWindowHint {
    index: usize,
    hints: Vec<AnnotatedContent>,
}

impl PreparedInitialContext {
    pub(crate) fn render(
        mut self,
        step: &StepContext,
        ids: AutoCompactWindowIds,
    ) -> (Vec<ResponseItem>, Vec<ResponseItem>) {
        if let Some(PreparedWindowHint { index, hints }) = self.window_hint {
            let hint = TokenBudgetContext::render_for_step(step, ids, hints);
            self.items.insert(index, hint);
        }
        (self.prefix, self.items)
    }
}

pub(crate) enum CompactedHistoryInstallation<'a> {
    /// Install a local audio-only checkpoint if this exact history is still current.
    AudioBudget {
        snapshot: &'a ContextManager,
        step: &'a StepContext,
    },
    Complete(
        CompactedHistoryMetadata,
        Option<(&'a CompactionTraceContext, &'a ContextManager)>,
    ),
    Prefix(PrefixCompactionInstallation<'a>),
}

impl From<CompactedHistoryMetadata> for CompactedHistoryInstallation<'_> {
    fn from(metadata: CompactedHistoryMetadata) -> Self {
        Self::Complete(metadata, None)
    }
}

pub(crate) enum ChildServiceTier {
    Requested(String),
    /// Internal reload supplies the parent's defaults. Restore a child-owned choice from history.
    Reload,
}

pub(crate) struct SessionSpawnArgs {
    pub(crate) child_service_tier: Option<ChildServiceTier>,
    pub(crate) attached_thread: bool,
    pub(crate) startup: Option<Arc<startup::SessionStartup>>,
    pub(crate) config: Config,
    pub(crate) request_country: codex_protocol::RequestCountry,
    pub(crate) prompt_cache_key: PromptCacheKey,
    pub(crate) allow_provider_model_fallback: bool,
    pub(crate) instructions: SessionInstructions,
    pub(crate) installation_id: String,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) runtime_auth: RuntimeAuthSlot,
    pub(crate) models_manager: SharedModelsManager,
    pub(crate) git_root_discovery: Arc<GitRootDiscovery>,
    pub(crate) environment_manager: Arc<EnvironmentManager>,
    pub(crate) skills_service: Arc<HostSkillsService>,
    pub(crate) plugins_manager: Arc<PluginsManager>,
    pub(crate) mcp_manager: Arc<McpManager>,
    pub(crate) network_proxy_hosting: crate::NetworkProxyHosting,
    pub(crate) code_mode_session_provider: Arc<dyn codex_code_mode::CodeModeSessionProvider>,
    pub(crate) extensions: Arc<codex_extension_api::ExtensionRegistry<crate::config::Config>>,
    pub(crate) conversation_history: InitialHistory,
    pub(crate) create_preparation: Option<ThreadStoreCreatePreparation>,
    pub(crate) resume_preparation: Option<ThreadStoreResumePreparation>,
    pub(crate) history_initialization: HistoryInitialization,
    pub(crate) disabled_plugin_ids: Option<Vec<String>>,
    pub(crate) requested_history_mode: Option<ThreadHistoryMode>,
    pub(crate) fork_persistence: ForkPersistence,
    pub(crate) session_source: SessionSource,
    pub(crate) forked_from_thread_id: Option<ThreadId>,
    pub(crate) parent_thread_id: Option<ThreadId>,
    pub(crate) thread_source: Option<ThreadSource>,
    pub(crate) originator: String,
    pub(crate) agent_control: AgentControlInit,
    pub(crate) dynamic_tools: Vec<DynamicToolSpec>,
    pub(crate) metrics_service_name: Option<String>,
    pub(crate) inherited_exec_policy: Option<Arc<ExecPolicyManager>>,
    pub(crate) inherited_environments: Option<TurnEnvironmentSnapshot>,
    pub(crate) inherited_model_id_mapping: Option<Arc<SessionModelIdMapping>>,
    /// Parent rollout trace used only to derive fresh spawned child traces.
    ///
    /// Root sessions and non-thread-spawn subagents pass a disabled context;
    /// `Session::new` creates the root trace itself when rollout tracing is enabled.
    pub(crate) parent_rollout_thread_trace: ThreadTraceContext,
    pub(crate) user_shell_override: Option<shell::Shell>,
    pub(crate) parent_trace: Option<W3cTraceContext>,
    pub(crate) environment_requests: Vec<TurnEnvironmentRequest>,
    pub(crate) thread_extension_init: ExtensionDataInit,
    pub(crate) turn_extension_init: ExtensionDataInit,
    pub(crate) client_mcp_extensions: ClientMcpExtensions,
    pub(crate) reserved_thread_id: Option<ThreadId>,
    pub(crate) analytics_events_client: Option<AnalyticsEventsClient>,
    pub(crate) image_store: Arc<dyn AttachmentStore>,
    pub(crate) thread_store: Arc<dyn ThreadStore>,
    pub(crate) attestation_provider: Option<Arc<dyn AttestationProvider>>,
    pub(crate) external_time_provider: Option<Arc<dyn TimeProvider>>,
    pub(crate) inherited_multi_agent_version: Option<MultiAgentVersion>,
    pub(crate) git_enrichment_policy: GitEnrichmentPolicy,
    pub(crate) windows_sandbox_proxy_settings_mode:
        codex_sandboxing::WindowsSandboxProxySettingsMode,
}

pub(crate) fn resolve_multi_agent_version(
    conversation_history: &InitialHistory,
    inherited_multi_agent_version: Option<MultiAgentVersion>,
) -> Option<MultiAgentVersion> {
    if inherited_multi_agent_version == Some(MultiAgentVersion::Disabled) {
        return Some(MultiAgentVersion::Disabled);
    }

    conversation_history
        .get_multi_agent_version()
        .or(inherited_multi_agent_version)
        .or(match conversation_history {
            InitialHistory::New | InitialHistory::Cleared => None,
            // Threads created before runtime metadata existed keep the legacy V1 tool surface.
            InitialHistory::Resumed(_) | InitialHistory::Forked(_) => Some(MultiAgentVersion::V1),
        })
}

// A resumed thread can reuse an internal turn ID. Identify each capture independently.
struct PreparationId(Uuid);

impl PreparationId {
    fn reserve(turn: &TurnContext) -> Option<Uuid> {
        // Startup and restore prewarm have a separate startup phase and no response turn.
        (turn.sub_id != INITIAL_SUBMIT_ID).then(Uuid::now_v7)
    }
}

// Attach the slot before timing selection so an extension-store lock wait counts as preparation.
type PendingPreparation = std::sync::OnceLock<DeferredPreparation>;

struct DeferredPreparation {
    id: Uuid,
    timing: StepPreparationTiming,
    available: Instant,
}

impl DeferredPreparation {
    fn summary(&self, selected: Instant, finished: Instant) -> (u64, [u64; 4]) {
        // Include the same retention work as a regular capture, excluding only
        // the interval during which the prepared candidate was awaiting selection.
        let deferred = selected.duration_since(self.available);
        (
            deferred.as_micros() as u64,
            self.timing.offsets(finished - deferred),
        )
    }
}

// The two branches overlap. All offsets share one monotonic origin.
struct StepPreparationTiming {
    started: Instant,
    instructions: Instant,
    tools: Instant,
    joined: Instant,
}

impl StepPreparationTiming {
    fn offsets(&self, end: Instant) -> [u64; 4] {
        [self.instructions, self.tools, self.joined, end]
            .map(|at| at.duration_since(self.started).as_micros() as u64)
    }
}

pub(crate) const INITIAL_SUBMIT_ID: &str = "";
pub(crate) const SUBMISSION_CHANNEL_CAPACITY: usize = 512;
// Allow short bursts, but avoid queuing a large status on every poll for a stalled client.
const MCP_PROGRESS_BACKLOG_LIMIT: usize = 8;
const CYBER_VERIFY_URL: &str = "https://chatgpt.com/cyber";
const CYBER_SAFETY_URL: &str = "https://developers.openai.com/codex/concepts/cyber-safety";

pub(crate) fn assign_missing_item_id(
    item: &mut ResponseItem,
    context_ids: &codex_thread_context_ids::ThreadContextIds,
) {
    if item.id().is_none_or(|id| id.is_empty())
        && let Some(prefix) = item.id_prefix()
    {
        item.set_id(Some(context_ids.next_item(prefix)));
    }
}

fn apply_mcp_argument_policy(
    features: &ManagedFeatures,
    event: &EventMsg,
    metadata: &mut Option<RolloutEventMetadata>,
) {
    if let EventMsg::ItemCompleted(ItemCompletedEvent {
        item: TurnItem::McpToolCall(_),
        ..
    }) = event
    {
        let preserve = !features.enabled(Feature::TruncateMcpArguments);
        if preserve || metadata.is_some() {
            metadata.get_or_insert_default().persist_full_mcp_arguments = preserve;
        }
    }
}

impl Session {
    fn compaction_resume_metadata(&self, state: &SessionState) -> CompactionResumeMetadata {
        CompactionResumeMetadata {
            next_item_ordinal: None,
            rejected_audio_file_ids: state.history.rejected_audio_file_ids(),
            spawn_environment_grant: state
                .session_configuration
                .original_config_do_not_use
                .spawn_environment_ids
                .clone()
                .map(|environment_ids| codex_history::SpawnEnvironmentGrant {
                    thread_id: self.thread_id(),
                    environment_ids,
                }),
            dynamic_tools: Some(Box::new(DynamicToolsSnapshot {
                thread_id: self.thread_id(),
                tools: state.persisted_dynamic_tools.to_vec(),
            })),
            observation_clock_floor_ms: None,
            multi_agent_version: self.multi_agent_version(),
            last_started_turn_id: state.last_started_turn_id.clone(),
            turn_attribution: state.turn_attribution.clone(),
            previous_turn_settings: state.previous_turn_settings(),
        }
    }

    pub(crate) async fn resolve_startup_model(
        models_manager: &dyn ModelsManager,
        config: &Config,
        session_source: &SessionSource,
        allow_provider_model_fallback: bool,
    ) -> CodexResult<(String, CatalogModel)> {
        // Child catalogs are initialized by their selector. Reading only memory here
        // preserves the loaded snapshot shared with the parent.
        let refresh_strategy = if session_source.is_non_root_agent() {
            RefreshStrategy::InMemory
        } else {
            RefreshStrategy::OnlineIfUncached
        };
        if !session_source.is_non_root_agent() {
            let _ = models_manager
                .list_models(refresh_strategy, config.http_client_factory())
                .await;
        }
        let model = models_manager
            .get_default_model(
                &config.model,
                allow_provider_model_fallback,
                refresh_strategy,
                config.http_client_factory(),
            )
            .await;
        if model.trim().is_empty() {
            return Err(CodexErr::InvalidRequest(
                "No models are available. Set `model` explicitly or check your model catalog configuration.".to_string(),
            ));
        }
        let model_info = models_manager
            .get_model_info(model.as_str(), &config.to_models_manager_config())
            .await;
        Ok((model, model_info))
    }

    /// Spawn and initialize a new session.
    /// Hide the concrete startup future from callers while keeping initialization lazy.
    #[inline(never)]
    pub(crate) fn spawn(
        args: SessionSpawnArgs,
    ) -> BoxFuture<'static, CodexResult<(Arc<Self>, SessionIo)>> {
        let tree_shutdown = args.agent_control.runtime().shutdown.clone();
        Box::pin(async move {
            let parent_trace = match args.parent_trace {
                Some(trace) => {
                    if codex_otel::context_from_w3c_trace_context(&trace).is_some() {
                        Some(trace)
                    } else {
                        warn!("ignoring invalid thread spawn trace carrier");
                        None
                    }
                }
                None => None,
            };
            let thread_spawn_span = info_span!("thread_spawn", otel.name = "thread_spawn");
            if let Some(trace) = parent_trace.as_ref() {
                let _ = set_parent_from_w3c_trace_context(&thread_spawn_span, trace);
            }
            let spawn = Self::spawn_internal(SessionSpawnArgs {
                parent_trace,
                ..args
            })
            .instrument(thread_spawn_span);
            tokio::select! {
                biased;
                _ = tree_shutdown.cancelled() => Err(CodexErr::TurnAborted),
                result = spawn => result,
            }
        })
    }

    // Construct the startup future outside the caller's poll frame.
    #[inline(never)]
    fn spawn_internal(
        args: SessionSpawnArgs,
    ) -> BoxFuture<'static, CodexResult<(Arc<Self>, SessionIo)>> {
        Box::pin(Self::initialize(args))
    }

    async fn initialize(args: SessionSpawnArgs) -> CodexResult<(Arc<Self>, SessionIo)> {
        let layers = &args.config.config_layer_stack;
        layers.ensure_config_server_applied()?;
        // The policy applies to the device hosting Core, regardless of the executor.
        if !layers.requirements().local_allowed() {
            return Err(CodexErr::InvalidRequest(
                "Local sessions are not allowed on this device.".to_string(),
            ));
        }
        args.config.validate_windows_mxc_requirement()?;
        let SessionSpawnArgs {
            attached_thread,
            startup,
            config,
            child_service_tier,
            request_country,
            prompt_cache_key,
            allow_provider_model_fallback,
            instructions,
            installation_id,
            auth_manager,
            runtime_auth,
            models_manager,
            git_root_discovery,
            environment_manager,
            skills_service,
            plugins_manager,
            mcp_manager,
            network_proxy_hosting,
            code_mode_session_provider,
            extensions,
            conversation_history,
            create_preparation,
            resume_preparation,
            history_initialization,
            disabled_plugin_ids,
            requested_history_mode,
            fork_persistence,
            session_source,
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator,
            agent_control,
            dynamic_tools,
            metrics_service_name,
            user_shell_override,
            inherited_exec_policy,
            inherited_environments,
            inherited_model_id_mapping,
            parent_rollout_thread_trace,
            parent_trace: _,
            environment_requests,
            mut thread_extension_init,
            turn_extension_init,
            client_mcp_extensions,
            reserved_thread_id,
            analytics_events_client,
            image_store,
            thread_store,
            attestation_provider,
            external_time_provider,
            inherited_multi_agent_version,
            git_enrichment_policy,
            windows_sandbox_proxy_settings_mode,
        } = args;
        let (tx_sub, rx_sub) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
        let (tx_event, rx_event) = async_channel::unbounded();

        let isolation = thread_extension_init
            .get::<codex_extension_api::SessionIsolation>()
            .map(|policy| *policy)
            .unwrap_or_default();
        // Manager-owned threads and inline delegates bind roots at the same startup boundary.
        let selected_capability_roots =
            match thread_extension_init.get::<Vec<SelectedCapabilityRoot>>() {
                Some(roots) => roots.as_ref().clone(),
                None => {
                    // Resume restores this thread's saved roots, including roots for environments
                    // it will select again later. New children inherit roots regardless of copied history.
                    let roots = if !matches!(&conversation_history, InitialHistory::Resumed(_))
                        && isolation == codex_extension_api::SessionIsolation::Inherit
                        && let Some(environments) = &inherited_environments
                    {
                        environments.selected_capability_roots()
                    } else {
                        conversation_history.get_selected_capability_roots()
                    };
                    if !roots.is_empty() {
                        thread_extension_init.insert(roots.clone());
                    }
                    roots
                }
            };
        let environment_selections =
            TurnEnvironmentSelection::select_all(environment_requests, &selected_capability_roots);
        // Enforce snapshot-only instructions for both managed and inline isolated sessions.
        let instructions = if isolation != codex_extension_api::SessionIsolation::Inherit {
            SessionInstructions {
                user: instructions.user,
                thread: instructions.thread,
                project_snapshot: instructions.project_snapshot,
                ..Default::default()
            }
        } else {
            instructions
        };
        let exec_policy = if isolation != codex_extension_api::SessionIsolation::Inherit {
            let source_requirements = config
                .config_layer_stack
                .requirements()
                .exec_policy
                .as_deref()
                .cloned()
                .map(Arc::new);
            let managed_policy = source_requirements
                .as_deref()
                .map_or_else(codex_execpolicy::Policy::empty, |policy| {
                    policy.as_ref().clone()
                });
            Arc::new(ExecPolicyManager::from_snapshot(
                Arc::new(managed_policy),
                source_requirements,
            ))
        } else if let Some(exec_policy) = &inherited_exec_policy {
            Arc::clone(exec_policy)
        } else {
            if !config
                .config_layer_stack
                .ignore_user_and_project_exec_policy_rules()
            {
                let codex_home = config.codex_home.clone();
                let policy_path = default_policy_path(codex_home.as_path());
                if let Err(err) = prefix_rule_migration(
                    codex_home.as_path(),
                    policy_path.as_path(),
                    BANNED_PREFIX_SUGGESTIONS,
                )
                .await
                {
                    tracing::warn!(error = %err, "failed to run prefix rule migration");
                }
            }
            Arc::new(
                ExecPolicyManager::load(&config.config_layer_stack)
                    .await
                    .map_err(|err| CodexErr::Fatal(format!("failed to load rules: {err}")))?,
            )
        };

        let mut config = Arc::new(config);
        let configured_runtime = crate::runtime_auth::runtime_for_config(
            &runtime_auth,
            config.as_ref(),
            Arc::clone(&auth_manager),
            &installation_id,
        );
        let (model, model_info) = Self::resolve_startup_model(
            models_manager.as_ref(),
            &config,
            &session_source,
            allow_provider_model_fallback,
        )
        .await?;
        // A side fork can inherit Persistent from either the parent or the server config.
        // Leave the effort unset so the resolved model supplies its default, if any.
        if matches!(&conversation_history, InitialHistory::Forked(_))
            && thread_source.as_ref().map(ThreadSource::as_str) == Some(ThreadSource::TUI_SIDE_CHAT)
            && matches!(
                config.model_reasoning_effort,
                None | Some(ReasoningEffortConfig::Persistent)
            )
        {
            let config = Arc::make_mut(&mut config);
            config.model_reasoning_effort = None;
            if model_info.default_reasoning_level == Some(ReasoningEffortConfig::Persistent) {
                // Prefer Medium when available, otherwise follow the catalog's order.
                let alternative = model_info
                    .supported_reasoning_levels
                    .iter()
                    .filter(|preset| preset.effort != ReasoningEffortConfig::Persistent)
                    .min_by_key(|preset| preset.effort != ReasoningEffortConfig::Medium)
                    .ok_or_else(|| {
                        CodexErr::InvalidRequest(format!(
                            "Model {model} has no non-persistent reasoning effort for side chats."
                        ))
                    })?;
                config.model_reasoning_effort = Some(alternative.effort.clone());
            }
        }
        let requested_approvals_reviewer = config
            .requested_approvals_reviewer
            .unwrap_or(config.approvals_reviewer);
        let trusted_guardian_reviewer = crate::guardian::is_basic_session_source(&session_source)
            && !matches!(conversation_history, InitialHistory::Resumed(_));
        if config
            .config_layer_stack
            .requirements()
            .auto_review_required_for_model(&model)
            && !trusted_guardian_reviewer
        {
            let permission_profile = config.permissions.effective_permission_profile();
            if permission_profile.enforcement() != SandboxEnforcement::External
                && permission_profile.network_sandbox_policy().is_enabled()
                && permission_profile
                    .file_system_sandbox_policy()
                    .has_legacy_full_disk_write_access()
            {
                let config = Arc::make_mut(&mut config);
                let permission_profile = PermissionProfile::workspace_write();
                config
                    .permissions
                    .set_permission_profile(permission_profile.clone())
                    .map_err(|err| CodexErr::InvalidRequest(err.to_string()))?;
                if let Some(network) = config.permissions.network.as_ref() {
                    config.permissions.network = Some(
                        network
                            .recompute_for_permission_profile(&permission_profile)
                            .map_err(|err| CodexErr::InvalidRequest(err.to_string()))?,
                    );
                }
            }
        }
        let reviewer = crate::config::resolve_guardian_reviewer(
            requested_approvals_reviewer,
            (!trusted_guardian_reviewer).then_some(model.as_str()),
            config.config_layer_stack.requirements(),
        )
        .map_err(|err| CodexErr::InvalidRequest(err.to_string()))?;
        {
            let config = Arc::make_mut(&mut config);
            config.requested_approvals_reviewer = Some(requested_approvals_reviewer);
            config.approvals_reviewer = reviewer;
        }
        if allow_provider_model_fallback
            && let Some(requested_model) = config.model.as_ref()
            && model != *requested_model
        {
            info!(
                model_provider = %config.model_provider_id,
                requested_model,
                fallback_model = %model,
                "replaced unavailable requested model with provider default"
            );
        }

        let auth = auth_manager.auth_cached();
        let startup_config = Arc::make_mut(&mut config);
        startup_config
            .prepare_token_budget_for_startup()
            .map_err(|err| CodexErr::InvalidRequest(err.to_string()))?;
        token_budget::apply_experimental_context(startup_config, auth.as_ref(), &model_info)?;
        // Keep the starting model's defaults out of the configuration used to build later turns.
        let turn_defaults = Arc::clone(&config);
        if let Some(budget) = token_budget::model_defaults(&config, &model_info) {
            token_budget::apply_model_defaults(Arc::make_mut(&mut config), budget);
        }
        let configured_config = Arc::clone(&config);
        let inherited =
            resolve_multi_agent_version(&conversation_history, inherited_multi_agent_version);
        // The feature selects the shared runtime. A fresh root's first turn selects
        // its tool version, which may differ from the startup model's preference.
        let multi_agent_version = if isolation == codex_extension_api::SessionIsolation::Explicit {
            Some(MultiAgentVersion::Disabled)
        } else if inherited.is_none()
            && !session_source.is_non_root_agent()
            && config.features.enabled(Feature::MultiAgentV2)
        {
            None
        } else {
            config
                .multi_agent_version_override(inherited.or(model_info.multi_agent_version))
                .or(inherited)
        };
        let history_mode = conversation_history.get_history_mode(
            requested_history_mode.unwrap_or_else(|| thread_store.default_history_mode()),
        );
        let base_instructions = config
            .base_instructions
            .clone()
            .or_else(|| conversation_history.get_base_instructions().map(|s| s.text))
            .unwrap_or_else(|| render_model_instructions(&model_info));

        // A fork records its initial catalog in the new thread's creation metadata.
        let dynamic_tools = if dynamic_tools.is_empty()
            && matches!(conversation_history, InitialHistory::Forked(_))
        {
            conversation_history.get_dynamic_tools().unwrap_or_default()
        } else {
            dynamic_tools
        };
        let disabled_plugin_ids = disabled_plugin_ids.unwrap_or_else(|| {
            let settings_owner = match &conversation_history {
                InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
                InitialHistory::Forked(_) => forked_from_thread_id,
                InitialHistory::New | InitialHistory::Cleared => None,
            };
            settings_owner
                .and_then(|thread_id| {
                    codex_history::latest_disabled_plugin_ids(
                        conversation_history.get_rollout_items(),
                        thread_id,
                    )
                })
                .map(<[String]>::to_vec)
                .unwrap_or_default()
        });
        // TODO (aibrahim): Consolidate config.model and config.model_reasoning_effort into config.collaboration_mode
        // to avoid extracting these fields separately and constructing CollaborationMode here.
        let saved_settings = conversation_history.resumed_thread_settings();
        let persisted_collaboration_mode = match &conversation_history {
            InitialHistory::Resumed(resumed) => saved_settings
                .map(|settings| &settings.collaboration_mode)
                .or_else(|| {
                    resumed
                        .history
                        .iter()
                        .rev()
                        .find_map(|item| match item {
                            RolloutItem::TurnContext(context) => {
                                Some(context.collaboration_mode.as_ref())
                            }
                            _ => None,
                        })
                        .flatten()
                }),
            InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
        };
        let collaboration_mode = CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model: model.clone(),
                reasoning_effort: config.model_reasoning_effort.clone(),
                developer_instructions: None,
            },
        };
        let collaboration_mode = persisted_collaboration_mode.map_or(collaboration_mode, |saved| {
            saved.with_updates(
                Some(model.clone()),
                Some(config.model_reasoning_effort.clone()),
                /*developer_instructions*/ None,
            )
        });
        let mut spawn_service_tier_override =
            saved_settings.and_then(|settings| settings.spawn_service_tier_override.clone());
        let service_tier = match child_service_tier {
            Some(ChildServiceTier::Requested(tier)) => {
                spawn_service_tier_override = Some(SpawnServiceTierOverride {
                    inherited_service_tier: config.service_tier.clone(),
                });
                Some(tier)
            }
            Some(ChildServiceTier::Reload) if spawn_service_tier_override.is_some() => {
                saved_settings.and_then(|settings| settings.service_tier.clone())
            }
            // A caller resuming a thread can explicitly change or clear its tier.
            Some(ChildServiceTier::Reload) | None => config.service_tier.clone(),
        };
        let initial_service_tier_warning = unsupported_service_tier_warning(
            service_tier.as_deref(),
            &config.features,
            &model_info,
        );
        let storage_originator = AuthStorageOriginator::from_client_name(&originator);
        let root_capabilities_restricted = session_source.is_non_root_agent()
            || thread_extension_init
                .get::<RestrictRootCapabilities>()
                .is_some();
        let enable_full_access_form_input = !root_capabilities_restricted
            && matches!(thread_source.as_ref(), Some(ThreadSource::User))
            && client_mcp_extensions.contains(OPENAI_STANDARD_FORM_INPUT_EXTENSION_ID);
        let provider_auth = thread_extension_init
            .get::<crate::guardian::GuardianReviewerInference>()
            .map_or_else(
                || codex_model_provider::ProviderAuthContext {
                    credentials: Arc::clone(&auth_manager),
                    runtime_auth: configured_runtime
                        .map(|runtime| (runtime, config.runtime_auth_mode)),
                },
                |inference| inference.0.auth.clone(),
            );
        // Replace any inherited context before startup hooks see this thread's effective auth.
        thread_extension_init.insert(provider_auth.clone());
        if config.guardian_model_provider.is_some()
            && thread_extension_init
                .get::<crate::guardian::GuardianInferenceContext>()
                .is_none()
        {
            return Err(CodexErr::InvalidRequest(
                "host-selected Guardian inference context is not initialized".to_string(),
            ));
        }
        let mut session_configuration = SessionConfiguration {
            turn_extension_init,
            provider: provider_auth.model_provider(config.model_provider.clone()),
            step_settings: Arc::new(StepSettings {
                request_country,
                collaboration_mode,
                effort_before_override: None,
                reasoning_summary: config.model_reasoning_summary,
                service_tier,
                spawn_service_tier_override,
                personality: config.personality,
                approval_policy: config.permissions.approval_policy.clone(),
                approvals_reviewer: config.approvals_reviewer,
            }),
            environments: environment_selections,
            model_info_overrides: config.to_models_manager_config().into(),
            developer_instructions: config.developer_instructions.clone(),
            base_instructions,
            permission_profile_state: session_permission_profile_state_from_config(&config)?,
            allow_login_shell: config.permissions.allow_login_shell,
            shell_environment_policy: config.permissions.shell_environment_policy.clone(),
            windows_sandbox_level: WindowsSandboxLevel::from_config(&config),
            windows_sandbox_type: config.effective_local_windows_sandbox_type(),
            use_legacy_landlock: config.features.use_legacy_landlock(),
            legacy_fallback_cwd: config.cwd.clone(),
            runtime_workspace_roots: config.workspace_roots.clone(),
            codex_home: config.codex_home.clone(),
            thread_name: None,
            disabled_plugin_ids,
            guardian_retention: config.guardian_retention_policy(),
            original_config_do_not_use: turn_defaults,
            metrics_service_name,
            app_server_client_name: None,
            app_server_client_version: None,
            trusted_guardian_reviewer,
            session_source,
            root_capabilities_restricted,
            history_mode,
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator,
            dynamic_tools: Arc::from(dynamic_tools),
            user_shell_override,
        };
        if matches!(conversation_history, InitialHistory::Resumed(_))
            && let Some(captured) = &inherited_environments
        {
            // A reloaded worker can keep FromThread only if it still infers the saved grant.
            let defaults = session_configuration.environment_defaults();
            for slot in &mut session_configuration.environments {
                if slot.config == EnvironmentConfigState::FromThread
                    && let Some(bound) = captured.get(&slot.environment_id)
                    && bound.inherited_offline()
                    && bound.selection().config
                        != EnvironmentConfigState::Ready(defaults.for_selection(slot))
                {
                    slot.config = EnvironmentConfigState::Failed(
                        "Resumed thread defaults differ from the verified grant.".into(),
                    );
                }
            }
        }
        let environment_selections = session_configuration.environments.clone();
        session_configuration
            .validate(&environment_selections)
            .map_err(|err| CodexErr::InvalidRequest(err.to_string()))?;
        crate::windows_sandbox::log_windows_sandbox_startup(&config);

        // Generate a unique ID for the lifetime of this session.
        let session_source_clone = session_configuration.session_source.clone();
        let (agent_status_tx, agent_status_rx) = watch::channel(AgentStatus::PendingInit);

        let session = Box::pin(Session::new(
            startup.clone(),
            session_configuration,
            attached_thread,
            prompt_cache_key,
            &environment_selections,
            config.clone(),
            instructions,
            installation_id,
            auth_manager.clone(),
            runtime_auth,
            models_manager.clone(),
            git_root_discovery,
            model_info,
            exec_policy,
            tx_event.clone(),
            agent_status_tx.clone(),
            conversation_history,
            history_initialization,
            fork_persistence,
            session_source_clone,
            skills_service,
            plugins_manager,
            mcp_manager.clone(),
            network_proxy_hosting,
            code_mode_session_provider,
            extensions,
            thread_extension_init,
            client_mcp_extensions,
            agent_control,
            reserved_thread_id,
            environment_manager,
            inherited_environments,
            inherited_model_id_mapping,
            analytics_events_client,
            image_store,
            thread_store,
            create_preparation,
            resume_preparation,
            parent_rollout_thread_trace,
            attestation_provider,
            external_time_provider,
            multi_agent_version,
            git_enrichment_policy,
            windows_sandbox_proxy_settings_mode,
        ))
        .await
        .map_err(|e| {
            error!("Failed to create session: {e:#}");
            match e.downcast::<CodexErr>() {
                Ok(error) => error,
                Err(error) => map_session_init_error(&error, &config.codex_home),
            }
        })?;
        if let Some(message) = initial_service_tier_warning {
            session
                .send_event_raw(Event {
                    id: INITIAL_SUBMIT_ID.to_owned(),
                    msg: EventMsg::Warning(WarningEvent { message }),
                })
                .await;
        }
        let thread_id = session.thread_id;

        // This task will run until Op::Shutdown is received.
        let tree_teardown = startup
            .as_ref()
            .and_then(|startup| startup.session_teardown(thread_id));
        let session_for_loop = Arc::clone(&session);
        let session_loop_handle = tokio::spawn(Box::pin(storage_originator.scope(async move {
            submission_loop(session_for_loop, configured_config, rx_sub)
                .instrument(info_span!("session_loop", thread_id = %thread_id))
                .await;
            if let Some(tree_teardown) = tree_teardown {
                tree_teardown.complete();
            }
        })));
        let io = SessionIo {
            tx_sub,
            rx_event,
            agent_status: agent_status_rx,
            session_loop_termination: session_loop_termination_from_handle(session_loop_handle),
        };

        if let Some(startup) = startup {
            let _ = startup.io.set(io.clone());
            startup.take_persistence().await.commit();
        }
        // A required MCP server must not block startup waiting for form input.
        if enable_full_access_form_input {
            session.services.mcp_runtime.enable_full_access_form_input();
        }
        Ok((session, io))
    }
}

impl SessionIo {
    /// Submit the `op` wrapped in a `Submission` with a unique ID.
    pub(crate) async fn submit(
        &self,
        op: impl Into<WithTurnExtensionData<Op>>,
    ) -> CodexResult<String> {
        self.submit_with_trace(
            op, /*trace*/ None, /*parent_turn_id*/ None, /*root_turn_id*/ None,
            /*residency_guard*/ None, /*message_delivery*/ None,
        )
        .await
    }

    pub(crate) async fn submit_with_trace(
        &self,
        op: impl Into<WithTurnExtensionData<Op>>,
        trace: Option<W3cTraceContext>,
        parent_turn_id: Option<String>,
        root_turn_id: Option<String>,
        residency_guard: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
        message_delivery: Option<crate::agent_communication::MessageDelivery>,
    ) -> CodexResult<String> {
        let id = new_submission_id();
        let WithTurnExtensionData {
            request: op,
            turn_extension_init,
        } = op.into();
        let sub = Submission {
            id: id.clone(),
            op: op.into(),
            turn_extension_init,
            trace,
            parent_turn_id,
            root_turn_id,
            residency_guard,
            message_delivery,
        };
        self.submit_with_id(Box::new(sub)).await?;
        Ok(id)
    }

    /// Use sparingly: prefer `submit()` so submission IDs are generated consistently.
    pub(crate) async fn submit_with_id(&self, mut sub: Box<Submission>) -> CodexResult<()> {
        if sub.trace.is_none() {
            sub.trace = current_span_w3c_trace_context();
        }
        self.tx_sub
            .send(sub)
            .await
            .map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(())
    }

    /// Submits an ordered turn-input call and waits only for Core's routing decision.
    ///
    /// Once queued, dropping the waiter does not retract the call. If the
    /// session loop exits before replying, the caller gets `InternalAgentDied`.
    pub(crate) async fn submit_turn_input(
        &self,
        request: impl Into<WithTurnExtensionData<TurnInputRequest<ResolvedUserInput>>>,
        mode: TurnInputMode,
    ) -> CodexResult<TurnInputSubmission> {
        let id = new_submission_id();
        let (reply_tx, reply_rx) = oneshot::channel();
        let WithTurnExtensionData {
            mut request,
            turn_extension_init,
        } = request.into();
        let trace = request.trace.take();
        self.submit_with_id(Box::new(Submission {
            id,
            op: SubmissionOp::TurnInput {
                request: Box::new(request),
                mode,
                reply: reply_tx,
            },
            trace,
            turn_extension_init,
            parent_turn_id: None,
            root_turn_id: None,
            residency_guard: None,
            message_delivery: None,
        }))
        .await?;
        reply_rx.await.unwrap_or(Err(CodexErr::InternalAgentDied))
    }

    pub(crate) async fn submit_recover_turn(
        &self,
        thread_settings: ThreadSettingsOverrides,
        start_options: TurnStartOptions,
        trace: Option<W3cTraceContext>,
        turn_id: String,
        turn_extension_init: Option<ExtensionDataInit>,
    ) -> CodexResult<TurnInputSubmission> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.submit_with_id(Box::new(Submission {
            id: turn_id,
            op: Op::RecoverTurn {
                thread_settings,
                start_options,
                reply: reply_tx,
            }
            .into(),
            trace,
            turn_extension_init,
            parent_turn_id: None,
            root_turn_id: None,
            residency_guard: None,
            message_delivery: None,
        }))
        .await?;
        reply_rx.await.unwrap_or(Err(CodexErr::InternalAgentDied))
    }

    pub(crate) async fn shutdown_and_wait(&self) -> CodexResult<()> {
        let session_loop_termination = self.session_loop_termination.clone();
        match self.submit(Op::Shutdown).await {
            Ok(_) => {}
            Err(err) if matches!(err.details(), CodexErrorDetails::InternalAgentDied) => {}
            Err(err) => return Err(err),
        }
        session_loop_termination.await;
        Ok(())
    }

    pub(crate) async fn next_event(&self) -> CodexResult<Event> {
        let event = self
            .rx_event
            .recv()
            .await
            .map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(event)
    }

    pub(crate) async fn agent_status(&self) -> AgentStatus {
        self.agent_status.borrow().clone()
    }
}

/// Generate a core submission ID. App-server exposes submission IDs that
/// create turns as a public-facing turn ID.
///
/// Some use cases take advantage of the fact that these are UUID7 which
/// encodes a timestamp, so think carefully before changing this.
pub(crate) fn new_submission_id() -> String {
    Uuid::now_v7().to_string()
}

pub(crate) fn get_service_tier(
    configured_service_tier: Option<String>,
    features: &Features,
    model_info: &ModelInfo,
) -> Option<String> {
    let service_tier = configured_service_tier?;
    if service_tier == ServiceTier::Flex.request_value() {
        return Some(service_tier);
    }
    if features.service_tier_enabled(&service_tier)
        && (service_tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE
            || model_info.supports_service_tier(&service_tier))
    {
        return Some(service_tier);
    }
    None
}

fn unsupported_service_tier_warning(
    configured_service_tier: Option<&str>,
    features: &Features,
    model_info: &ModelInfo,
) -> Option<String> {
    let service_tier = configured_service_tier.filter(|service_tier| {
        features.service_tier_enabled(service_tier)
            && *service_tier != SERVICE_TIER_DEFAULT_REQUEST_VALUE
            && !model_info.supports_service_tier(service_tier)
    })?;
    Some(format!(
        "Configured service tier `{service_tier}` is not advertised as supported for model `{}` and will be omitted from requests.",
        model_info.slug
    ))
}

fn session_permission_profile_state_from_config(
    config: &Config,
) -> CodexResult<PermissionProfileState> {
    Ok(config.permissions.permission_profile_state().clone())
}

#[cfg(test)]
pub(crate) fn completed_session_loop_termination() -> SessionLoopTermination {
    futures::future::ready(()).boxed().shared()
}

pub(crate) fn session_loop_termination_from_handle(
    handle: JoinHandle<()>,
) -> SessionLoopTermination {
    async move {
        let _ = handle.await;
    }
    .boxed()
    .shared()
}

async fn thread_title_from_thread_store(
    live_thread: Option<&LiveThread>,
    thread_store: &Arc<dyn ThreadStore>,
    conversation_id: ThreadId,
) -> Option<String> {
    let thread = match live_thread {
        Some(live_thread) => {
            live_thread
                .read_thread(
                    /*include_archived*/ true, /*include_history*/ false,
                )
                .await
        }
        None => {
            thread_store
                .read_thread(ReadThreadParams {
                    thread_id: conversation_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
        }
    }
    .ok()?;

    let title = thread.name.as_deref()?.trim();
    (!title.is_empty() && thread.preview.trim() != title).then(|| title.to_string())
}

#[instrument(
    name = "tool_contributor.prepare_for_step",
    level = "info",
    skip_all,
    fields(contributor = contributor.trace_name())
)]
async fn prepare_tool_contributor_for_step(
    contributor: &dyn codex_extension_api::ToolContributor,
    input: codex_extension_api::StepPreparationInput<'_>,
    cancellation_token: &CancellationToken,
) -> Result<(), codex_async_utils::CancelErr> {
    contributor
        .prepare_for_step(input)
        .or_cancel(cancellation_token)
        .await
}

impl Session {
    pub(crate) async fn app_server_client_metadata(&self) -> AppServerClientMetadata {
        let state = self.state.lock().await;
        AppServerClientMetadata {
            client_name: state.session_configuration.app_server_client_name.clone(),
            client_version: state
                .session_configuration
                .app_server_client_version
                .clone(),
        }
    }

    fn managed_network_proxy_active_for_permission_profile(
        permission_profile: &PermissionProfile,
    ) -> bool {
        !matches!(permission_profile, PermissionProfile::Disabled)
    }

    /// Builds the `x-codex-beta-features` header value for this session.
    ///
    /// `ModelClient` is session-scoped and intentionally does not depend on the full `Config`, so
    /// we precompute the comma-separated list of enabled experimental feature keys at session
    /// creation time and thread it into the client. Remote compaction stays advertised unconditionally.
    fn build_model_client_beta_features_header(config: &Config) -> Option<String> {
        Some(
            FEATURES
                .iter()
                .filter(|spec| {
                    spec.id == Feature::RemoteCompactionV2
                        || (spec.stage.experimental_menu_description().is_some()
                            && config.features.enabled(spec.id))
                })
                .map(|spec| spec.key)
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_managed_network_proxy(
        spec: &crate::config::NetworkProxySpec,
        exec_policy: &codex_execpolicy::Policy,
        permission_profile: &PermissionProfile,
        hosting: crate::NetworkProxyHosting,
        windows_sandbox_type: SandboxType,
        network_policy_decider: Option<Arc<dyn codex_network_proxy::NetworkPolicyDecider>>,
        blocked_request_observer: Option<Arc<dyn codex_network_proxy::BlockedRequestObserver>>,
        managed_network_requirements_enabled: bool,
        audit_metadata: NetworkProxyAuditMetadata,
    ) -> anyhow::Result<(StartedNetworkProxy, Option<SessionNetworkProxyRuntime>)> {
        let spec = spec
            .with_exec_policy_network_rules(exec_policy)
            .map_err(|err| {
                tracing::warn!(
                    "failed to apply execpolicy network rules to managed proxy; continuing with configured network policy: {err}"
                );
                err
            })
            .unwrap_or_else(|_| spec.clone());
        let network_proxy = spec
            .start_proxy(
                hosting,
                permission_profile,
                managed_proxy_routing_for_windows_sandbox(windows_sandbox_type),
                local_binding_policy_for_sandbox(windows_sandbox_type, Some(std::env::consts::OS)),
                network_policy_decider,
                blocked_request_observer,
                managed_network_requirements_enabled,
                audit_metadata,
            )
            .await
            .map_err(|err| anyhow::anyhow!("failed to start managed network proxy: {err}"))?;
        let session_network_proxy =
            network_proxy
                .proxy()
                .local_runtime()
                .map(|local| SessionNetworkProxyRuntime {
                    http_addr: local.http_addr().to_string(),
                    socks_addr: local.socks_addr().to_string(),
                });
        Ok((network_proxy, session_network_proxy))
    }

    async fn refresh_managed_network_proxy_for_current_permission_profile(&self) {
        let Ok(_refresh_guard) = self.managed_network_proxy_refresh_lock.acquire().await else {
            error!("managed network proxy refresh semaphore closed");
            return;
        };
        let session_configuration = {
            let state = self.state.lock().await;
            state.session_configuration.clone()
        };
        let Some(spec) = session_configuration
            .original_config_do_not_use
            .permissions
            .network
            .as_ref()
            .cloned()
        else {
            self.services.network_proxy.store(None);
            self.services
                .turn_environments
                .set_snapshot_credential_broker(SnapshotCredentialBrokerState::Inactive);
            return;
        };

        let spec = match spec
            .recompute_for_permission_profile(&session_configuration.permission_profile())
        {
            Ok(spec) => spec,
            Err(err) => {
                warn!("failed to rebuild managed network proxy policy for sandbox change: {err}");
                return;
            }
        };
        let current_exec_policy = self.services.exec_policy.current();
        let spec = match spec.with_exec_policy_network_rules(current_exec_policy.as_ref()) {
            Ok(spec) => spec,
            Err(err) => {
                warn!(
                    "failed to apply execpolicy network rules while refreshing managed network proxy: {err}"
                );
                spec
            }
        };
        // Disabled specs still carry managed requirements and constraints, but they do not have
        // listeners and must not be exposed as active managed proxy runtimes.
        if !spec.enabled() {
            self.services.network_proxy.store(None);
            self.services
                .turn_environments
                .set_snapshot_credential_broker(SnapshotCredentialBrokerState::Inactive);
            return;
        }
        let managed_proxy_routing =
            managed_proxy_routing_for_windows_sandbox(session_configuration.windows_sandbox_type);
        let broker_enabled = spec.credential_broker_enabled();
        let started_proxy = self.services.network_proxy.load_full();
        let network_policy_decider = started_proxy
            .as_ref()
            .and_then(|started_proxy| started_proxy.network_policy_decider());
        if let Some(started_proxy) = started_proxy
            && started_proxy
                .proxy()
                .local_runtime()
                .is_none_or(|local| local.managed_proxy_routing() == managed_proxy_routing)
        {
            if let Err(err) = spec.apply_to_started_proxy(started_proxy.as_ref()).await {
                warn!("failed to refresh managed network proxy for sandbox change: {err}");
            } else {
                self.services
                    .turn_environments
                    .set_snapshot_credential_broker(if broker_enabled {
                        SnapshotCredentialBrokerState::for_proxy(started_proxy.proxy())
                    } else {
                        SnapshotCredentialBrokerState::Inactive
                    });
            }
            return;
        }

        match Self::start_managed_network_proxy(
            &spec,
            current_exec_policy.as_ref(),
            &session_configuration.permission_profile(),
            self.services.network_proxy_hosting,
            session_configuration.windows_sandbox_type,
            network_policy_decider,
            (self.services.network_proxy_hosting == crate::NetworkProxyHosting::Local).then(|| {
                build_blocked_request_observer(Arc::clone(&self.services.network_approval))
            }),
            self.services.managed_network_requirements_configured,
            self.services.network_proxy_audit_metadata.clone(),
        )
        .await
        {
            Ok((started_proxy, _session_network_proxy)) => {
                if broker_enabled {
                    self.services
                        .turn_environments
                        .set_snapshot_credential_broker(SnapshotCredentialBrokerState::for_proxy(
                            started_proxy.proxy(),
                        ));
                }
                self.services
                    .network_proxy
                    .store(Some(Arc::new(started_proxy)));
            }
            Err(err) => {
                self.services
                    .turn_environments
                    .set_snapshot_credential_broker(if broker_enabled {
                        SnapshotCredentialBrokerState::Unavailable
                    } else {
                        SnapshotCredentialBrokerState::Inactive
                    });
                warn!("failed to start managed network proxy for sandbox change: {err}");
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn codex_home(&self) -> AbsolutePathBuf {
        let state = self.state.lock().await;
        state.session_configuration.codex_home().clone()
    }

    pub(crate) fn subscribe_elicitation_pause_state(&self) -> watch::Receiver<bool> {
        self.services.elicitations.tool_results.subscribe()
    }

    pub(crate) fn mark_interrupted(&self) {
        self.agent_status.send_replace(AgentStatus::Interrupted);
    }

    pub(crate) fn is_interrupted(&self) -> bool {
        matches!(*self.agent_status.borrow(), AgentStatus::Interrupted)
    }

    pub(crate) fn get_tx_event(&self) -> Sender<Event> {
        self.tx_event.clone()
    }

    pub(crate) fn state_db(&self) -> Option<state_db::StateDbHandle> {
        self.services.state_db.clone()
    }

    pub(crate) fn live_thread_for_persistence(
        &self,
        operation: &str,
    ) -> anyhow::Result<&LiveThread> {
        self.live_thread()
            .ok_or_else(|| anyhow::anyhow!("Session persistence is disabled; cannot {operation}."))
    }

    pub(crate) fn live_thread(&self) -> Option<&LiveThread> {
        self.services.live_thread.as_ref()
    }

    pub(crate) async fn set_thread_memory_mode(
        self: &Arc<Self>,
        mode: ThreadMemoryMode,
    ) -> anyhow::Result<()> {
        handlers::persist_thread_memory_mode_update(self, mode).await
    }

    /// Flush rollout writes and return the final durability-barrier result.
    #[instrument(name = "session.flush_rollout", level = "trace", skip_all)]
    pub(crate) async fn flush_rollout(&self) -> std::io::Result<()> {
        if let Some(live_thread) = self.live_thread() {
            live_thread.flush().await.map_err(std::io::Error::other)
        } else {
            Ok(())
        }
    }

    pub(crate) async fn try_ensure_rollout_materialized(
        &self,
        context: PersistContext,
    ) -> std::io::Result<()> {
        if let Some(live_thread) = self.live_thread() {
            live_thread
                .persist(context)
                .await
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }

    pub(crate) async fn ensure_rollout_materialized(&self, context: PersistContext) {
        if let Err(e) = self.try_ensure_rollout_materialized(context).await {
            warn!("failed to materialize thread persistence: {e}");
        }
    }

    fn next_internal_sub_id(&self) -> String {
        let id = self
            .next_internal_sub_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("auto-compact-{id}")
    }

    pub(crate) async fn get_total_token_usage(&self) -> i64 {
        let state = self.state.lock().await;
        state.get_total_token_usage()
    }

    pub(crate) async fn estimated_tokens_since_last_usage(&self) -> i64 {
        let state = self.state.lock().await;
        state
            .history
            .estimated_tokens_since_last_usage(/*use_file_image_dimensions*/ false)
    }

    pub(crate) async fn total_token_usage(&self) -> Option<TokenUsage> {
        let state = self.state.lock().await;
        state.token_info().map(|info| info.total_token_usage)
    }

    /// Returns the complete token usage snapshot currently cached for this session.
    ///
    /// Resume and fork reconstruction seed this state from the last persisted rollout
    /// `TokenCount` event. Callers that need to replay restored usage to a client
    /// should use this accessor instead of `total_token_usage`, because the app-server
    /// notification includes both total and last-turn usage.
    pub(crate) async fn token_usage_info(&self) -> Option<TokenUsageInfo> {
        let state = self.state.lock().await;
        state.token_info()
    }

    pub(crate) async fn last_sampling_cot_removed(&self) -> Option<bool> {
        self.state.lock().await.last_sampling_cot_removed
    }

    pub(crate) async fn get_estimated_token_count(
        &self,
        turn_context: &TurnContext,
    ) -> Option<i64> {
        let history = self.clone_history().await;
        history.estimate_token_count(turn_context)
    }

    pub(crate) async fn get_base_instructions(&self) -> BaseInstructions {
        let state = self.state.lock().await;
        BaseInstructions {
            text: state.session_configuration.base_instructions.clone(),
            provenance: state.base_instructions_provenance.clone(),
        }
    }

    /// Incremental windows carry both instructions and tool declarations in history.
    pub(crate) async fn top_level_instructions(
        &self,
        step: &StepContext,
    ) -> Option<BaseInstructions> {
        if self.current_window_uses_incremental_tools(step).await {
            None
        } else {
            Some(self.get_prompt_base_instructions().await)
        }
    }

    /// Render the request copy without changing instructions persisted or inherited by forks.
    pub(crate) async fn get_prompt_base_instructions(&self) -> BaseInstructions {
        let config = self.get_config().await;
        let instructions = self.get_base_instructions().await;
        if !config.update_plan_enabled
            && config.model_catalog.is_none()
            && matches!(
                instructions.provenance,
                Some(BaseInstructionsProvenance::Model { .. })
            )
        {
            BaseInstructions {
                text: codex_prompts::without_update_plan_instructions(&instructions.text),
                ..instructions
            }
        } else {
            instructions
        }
    }

    // Merges connector IDs into the session-level explicit connector selection.
    #[tracing::instrument(
        level = "trace",
        skip_all,
        fields(connector_count = connector_ids.len())
    )]
    pub(crate) async fn merge_connector_selection(
        &self,
        connector_ids: HashSet<String>,
    ) -> HashSet<String> {
        let mut state = self.state.lock().await;
        state.merge_connector_selection(connector_ids)
    }

    // Returns the connector IDs currently selected for this session.
    pub(crate) async fn get_connector_selection(&self) -> HashSet<String> {
        let state = self.state.lock().await;
        state.get_connector_selection()
    }

    // Clears connector IDs that were accumulated for explicit selection.
    pub(crate) async fn clear_connector_selection(&self) {
        let mut state = self.state.lock().await;
        state.clear_connector_selection();
    }

    async fn record_initial_history(&self, conversation_history: InitialHistory) {
        let (is_subagent, is_paginated_subagent) = {
            let state = self.state.lock().await;
            let session_configuration = &state.session_configuration;
            (
                session_configuration.session_source.is_non_root_agent(),
                matches!(
                    session_configuration.history_mode,
                    ThreadHistoryMode::Paginated
                ) && matches!(
                    session_configuration.thread_source.as_ref(),
                    Some(ThreadSource::Subagent | ThreadSource::GuardianReview)
                ),
            )
        };
        let has_prior_user_turns = initial_history_has_prior_user_turns(&conversation_history);
        {
            let mut state = self.state.lock().await;
            state.set_next_turn_is_first(!has_prior_user_turns);
        }
        let turn_context = match conversation_history {
            InitialHistory::New | InitialHistory::Cleared => {
                // Defer initial context insertion until the first real turn starts so
                // turn/start overrides can be merged before we write model-visible context.
                self.set_previous_turn_settings(/*previous_turn_settings*/ None)
                    .await;
                None
            }
            InitialHistory::Resumed(resumed_history) => {
                let turn_context = self.new_default_turn().await;
                let rollout_items = resumed_history.history;
                if matches!(
                    rollout_items
                        .iter()
                        .rev()
                        .find_map(|item| { item.event_msg().and_then(agent_status_from_event) }),
                    Some(AgentStatus::Interrupted)
                ) {
                    self.agent_status.send_replace(AgentStatus::Interrupted);
                }
                let previous_turn_settings = self
                    .apply_rollout_reconstruction(&turn_context, &rollout_items)
                    .await;

                // If resuming, warn when the last recorded model differs from the current one.
                let curr: &str = turn_context.model_info().slug.as_str();
                if let Some(prev) = previous_turn_settings
                    .as_ref()
                    .map(|settings| settings.model.as_str())
                    .filter(|model| *model != curr)
                {
                    warn!("resuming session with different model: previous={prev}, current={curr}");
                    self.send_event(
                        &turn_context,
                        EventMsg::Warning(WarningEvent {
                            message: format!(
                                "This session was recorded with model `{prev}` but is resuming with `{curr}`. \
                         Consider switching back to `{prev}` as it may affect Codex performance."
                            ),
                        }),
                    )
                    .await;
                }

                // Seed usage info from the recorded rollout so UIs can show token counts
                // immediately on resume/fork.
                if let Some(info) = Self::last_token_info_from_rollout(&rollout_items) {
                    let mut state = self.state.lock().await;
                    state.set_token_info(Some(info));
                }
                self.state.lock().await.latest_token_usage_record =
                    Self::last_token_usage_record_from_rollout(&rollout_items);

                let thread_id = self.thread_id();
                let current_settings = self.thread_settings_snapshot().await;
                let persisted_settings = rollout_items.iter().rev().find_map(|item| match item {
                    RolloutItem::EventMsg {
                        event: EventMsg::ThreadSettingsApplied(event),
                        ..
                    } if event.thread_id == Some(thread_id) => Some(&event.thread_settings),
                    _ => None,
                });
                // Persist changed effective settings even when no turn follows the resume.
                if persisted_settings != Some(&current_settings) {
                    self.persist_rollout_items(&[RolloutItem::EventMsg(
                        EventMsg::ThreadSettingsApplied(ThreadSettingsAppliedEvent {
                            thread_id: Some(thread_id),
                            thread_settings: current_settings,
                        }),
                    )])
                    .await;
                }

                // Defer seeding the session's initial context until the first turn starts so
                // turn/start overrides can be merged before we write model-visible context.
                if !is_subagent {
                    let _ = self.flush_rollout().await;
                }
                None
            }
            InitialHistory::Forked(mut rollout_items) => {
                let turn_context = self.new_default_turn().await;
                for record in &mut rollout_items {
                    if let RolloutItem::ResponseItem(envelope) = record {
                        self.assign_missing_response_item_id(&mut envelope.item);
                    }
                }
                self.apply_rollout_reconstruction(&turn_context, &rollout_items)
                    .await;

                // Seed usage info from the recorded rollout so UIs can show token counts
                // immediately on resume/fork.
                if let Some(info) = Self::last_token_info_from_rollout(&rollout_items) {
                    let mut state = self.state.lock().await;
                    state.set_token_info(Some(info));
                }
                self.state.lock().await.latest_token_usage_record =
                    Self::last_token_usage_record_from_rollout(&rollout_items);

                let thread_settings_applied =
                    RolloutItem::EventMsg(thread_settings::applied_event(self).await);
                match &self.fork_persistence {
                    ForkPersistence::Referenced {
                        inherited_item_count,
                        ..
                    } => {
                        // Ancestor records remain behind history_base; only effective child
                        // settings and boundaries synthesized by snapshot processing are local.
                        rollout_items.drain(..*inherited_item_count);
                        rollout_items.insert(0, thread_settings_applied);
                    }
                    ForkPersistence::Copied | ForkPersistence::CopiedDeferred
                        if is_paginated_subagent =>
                    {
                        // Paginated subagents already persist inherited context when their live
                        // thread is created.
                        rollout_items.clear();
                        rollout_items.push(thread_settings_applied);
                    }
                    ForkPersistence::Copied | ForkPersistence::CopiedDeferred => {
                        // A review's usage belongs only to the thread that requested it.
                        rollout_items.retain(|item| {
                            !matches!(item.event_msg(), Some(EventMsg::RawResponseCompleted(event)) if event.guardian.is_some())
                        });
                        // Keep the copied prefix and effective child settings in one append so a
                        // cold resume cannot observe inherited settings as the latest value.
                        rollout_items.push(thread_settings_applied);
                    }
                }
                self.persist_rollout_items(&rollout_items).await;
                if self.preserve_parent_tool_declarations() {
                    let notice = DeveloperInstructions::new(
                        "<mcp_tools>\nMCP tools are unavailable for this request.\n</mcp_tools>",
                    )
                    .with_metadata(ContentItemMetadata::tool(/*namespace*/ None));
                    self.record_conversation_items(
                        &turn_context,
                        turn_context.model_info(),
                        &[ContextualUserFragment::into(notice)],
                    )
                    .await;
                }

                // Agent spawn owns its final durability barrier so it can overlap the edge write.
                let persist_context = match self.fork_persistence {
                    ForkPersistence::CopiedDeferred => PersistContext::SubagentSpawn,
                    ForkPersistence::Copied | ForkPersistence::Referenced { .. } => {
                        PersistContext::Standard
                    }
                };
                self.ensure_rollout_materialized(persist_context).await;

                // Flush after seeding history and any persisted rollout copy.
                if !is_subagent {
                    let _ = self.flush_rollout().await;
                }
                Some(turn_context)
            }
        };
        if let Some(turn_context) = turn_context
            && turn_context.config.memories.disable_on_external_context
        {
            let history = self.clone_history().await;
            if let Some(item) = history
                .raw_items()
                .find(|item| matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. }))
            {
                mark_thread_memory_mode_polluted_if_external_context(self, &turn_context, item)
                    .await;
            }
        }
    }

    #[instrument(
        level = "trace",
        skip_all,
        fields(
            thread_id = %self.thread_id(),
            rollout_item_count = rollout_items.len()
        )
    )]
    async fn apply_rollout_reconstruction(
        &self,
        turn_context: &Arc<TurnContext>,
        rollout_items: &[RolloutItem],
    ) -> Option<PreviousTurnSettings> {
        if let Some(history) = &self.realtime_history {
            let mut history = history.lock().await;
            history.observation_clock.restore(rollout_items);
            history.restore_handoffs(rollout_items);
        }
        let rollout_reconstruction::RolloutReconstruction {
            mut history,
            rejected_audio_file_ids,
            retained_context,
            guardian_history,
            last_started_turn_id,
            previous_turn_settings,
            reference_context_item,
            turn_attribution,
            world_state_baseline,
            window_number,
            first_window_id,
            previous_window_id,
            window_id,
        } = self
            .reconstruct_history_from_rollout(turn_context, rollout_items)
            .await;
        // An automatic turn can have a persisted routing override without establishing the
        // user-turn context baseline. Recover its own latest context by surviving turn ID.
        let restored_turn_routing = turn_attribution.as_ref().and_then(|turn| {
            rollout_items
                .iter()
                .rev()
                .find_map(|item| match item {
                    RolloutItem::TurnContext(context)
                        if context.turn_id.as_deref() == Some(turn.turn_id.as_str()) =>
                    {
                        Some(context)
                    }
                    _ => None,
                })
                .and_then(|context| context.direct_only_tool_namespaces.clone())
                .map(|namespaces| (turn.turn_id.clone(), namespaces))
        });
        // Prepare inline images in memory on resume or fork. Keep file references as they are.
        // The inline store avoids uploads, and replay leaves the saved history untouched.
        // Skip resize notices here so replay doesn't add messages to the conversation.
        // Bound replay future size now that image preparation can await storage.
        let _ = Box::pin(prepare_image_response_items(
            &self.thread_id.to_string(),
            turn_context.config.ephemeral,
            &mut history,
            ImagePreparationMode::for_replay(&turn_context.config.features),
            ImageResizeNoticeMode::Disabled,
            &InlineAttachmentStore,
        ))
        .await;
        for envelope in &mut history {
            prepare_audio_response_items(std::slice::from_mut(&mut envelope.item));
        }
        file_audio::resolve(self, file_audio::file_ids(&history).cloned().collect()).await;
        // Ordinary replay needs no reviewer refresh. Only an opaque
        // checkpoint can make reconstruction depend on reviewer compatibility.
        let reviewer_compaction_hash = if codex_history::CompactionCheckpoint::latest(&history)
            .is_some_and(codex_history::CompactionCheckpoint::is_usable)
            && turn_context.config.guardian_reuses_parent_compaction()
        {
            let context = crate::guardian::GuardianReviewContext::from(turn_context);
            crate::guardian::resolve_review_model(self, &context)
                .await
                .ok()
                .and_then(|(_, reviewer)| reviewer.comp_hash.clone())
        } else {
            None
        };
        {
            let mut state = self.state.lock().await;
            state.replace_annotated_history(
                history,
                reference_context_item,
                HistoryReplacement::Reset,
            );
            state.history.restored_through_sequence = state.history.input_sequence();
            if !self.services.executed_tool_calls.captures_result_bodies() {
                // Partial output advances the history checkpoint even if the sample failed.
                let hosted = turn_context.config.multi_agent_v2.disable_native_tools;
                let recipient =
                    (!hosted).then_some(turn_context.turn_metadata_state.agent_name.as_str());
                let mut pending = Arc::<crate::turn_metadata::PendingReports>::default();
                pending.record_unknown(state.history.annotated_items(), recipient);
                state.pending_reports = pending;
            }
            state
                .history
                .restore_rejected_audio_file_ids(rejected_audio_file_ids);
            state.history.restore_review_context(
                Some(&retained_context),
                guardian_history.as_ref(),
                reviewer_compaction_hash.as_deref(),
            );
            state.last_started_turn_id = last_started_turn_id;
            state.turn_attribution = turn_attribution;
            state.restored_turn_routing = restored_turn_routing;
            if let Some(mut world_state) = world_state_baseline {
                // Handles belong to this runtime; a saved checkpoint can also lag its fragment.
                world_state.invalidate_section("command_sessions");
                state.history.set_world_state_baseline(world_state);
            }
            let fallback_ids = state.auto_compact_window_ids();
            let window_id = window_id.unwrap_or_else(|| fallback_ids.window_id.clone());
            state.restore_auto_compact_window(
                window_number,
                AutoCompactWindowIds {
                    first_window_id: first_window_id.unwrap_or_else(|| window_id.clone()),
                    previous_window_id,
                    window_id,
                },
            );
            state.set_previous_turn_settings(previous_turn_settings.clone());
        }
        let prefix_tokens = if matches!(
            turn_context.config.model_auto_compact_token_limit_scope,
            AutoCompactTokenLimitScope::BodyAfterPrefix
        ) {
            let history = self.clone_history().await;
            let base_instructions = self.get_base_instructions().await;
            history.estimate_token_count_with_base_instructions(&base_instructions)
        } else {
            None
        };
        if let Some(prefix_tokens) = prefix_tokens {
            self.set_auto_compact_window_estimated_prefill_for_scope(turn_context, prefix_tokens)
                .await;
        }
        previous_turn_settings
    }

    async fn set_auto_compact_window_estimated_prefill_for_scope(
        &self,
        turn_context: &TurnContext,
        tokens: i64,
    ) {
        if !matches!(
            turn_context.config.model_auto_compact_token_limit_scope,
            AutoCompactTokenLimitScope::BodyAfterPrefix
        ) {
            return;
        }

        let mut state = self.state.lock().await;
        state.set_auto_compact_window_estimated_prefill(tokens);
    }

    fn last_token_info_from_rollout(rollout_items: &[RolloutItem]) -> Option<TokenUsageInfo> {
        rollout_items.iter().rev().find_map(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::TokenCount(ev),
                ..
            } => ev.info.clone(),
            _ => None,
        })
    }

    fn last_token_usage_record_from_rollout(
        rollout_items: &[RolloutItem],
    ) -> Option<TokenUsageRecord> {
        for item in rollout_items.iter().rev() {
            match item {
                RolloutItem::TokenUsageRecord(record) => return Some(record.clone()),
                RolloutItem::Compacted(compacted) => {
                    return compacted.latest_token_usage_record.clone();
                }
                _ => {}
            }
        }
        None
    }

    async fn previous_turn_settings(&self) -> Option<PreviousTurnSettings> {
        let state = self.state.lock().await;
        state.previous_turn_settings()
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub(crate) async fn set_previous_turn_settings(
        &self,
        previous_turn_settings: Option<PreviousTurnSettings>,
    ) {
        let mut state = self.state.lock().await;
        state.set_previous_turn_settings(previous_turn_settings);
    }

    pub(crate) async fn update_settings(
        &self,
        updates: SessionSettingsUpdate,
    ) -> ConstraintResult<SessionSettingsCommit> {
        let Some(commit) = self.update_settings_if(updates, |_, _| true).await? else {
            unreachable!("unconditional settings updates must commit");
        };
        Ok(commit)
    }

    /// Evaluates the caller's synchronous predicate against the current configuration
    /// and validated candidate under the same state lock used for publication.
    /// This prevents a stale admission decision. Rejection has no settings or runtime
    /// effects.
    ///
    /// The predicate must be fast and side-effect-free. It must not block, acquire
    /// other locks, or call back into `Session`.
    ///
    /// Returns any host receipt for the caller to await when it needs acknowledgment.
    async fn update_settings_if(
        &self,
        updates: SessionSettingsUpdate,
        should_commit: impl FnOnce(&SessionConfiguration, &SessionConfiguration) -> bool + Send,
    ) -> ConstraintResult<Option<SessionSettingsCommit>> {
        let notify_config_contributors = !self.services.extensions.config_contributors().is_empty();
        let windows_sandbox_changed;
        let (
            commit,
            previous_config,
            new_config,
            refresh_network_proxy,
            mcp_inputs_changed,
            credential_masking_warning,
        ) = {
            let mut state = self.state.lock().await;
            let updated = match self.prepare_settings(&state.session_configuration, &updates) {
                Ok(updated) => updated,
                Err(err) => {
                    warn!("rejected session settings update: {err}");
                    return Err(err);
                }
            };

            if !should_commit(&state.session_configuration, &updated) {
                return Ok(None);
            }

            let credential_masking_warning = updated
                .original_config_do_not_use
                .credential_masking_warning(&updated.permission_profile())
                .filter(|warning| {
                    Some(*warning)
                        != state
                            .session_configuration
                            .original_config_do_not_use
                            .credential_masking_warning(
                                &state.session_configuration.permission_profile(),
                            )
                });
            let previous_config = notify_config_contributors
                .then(|| Self::build_effective_session_config(&state.session_configuration));
            let current = &state.session_configuration;
            let refresh_network_proxy = current.permission_profile()
                != updated.permission_profile()
                || current.original_config_do_not_use.permissions.network
                    != updated.original_config_do_not_use.permissions.network;
            let root_service_tier_changed = updated.parent_thread_id.is_none()
                && state.session_configuration.step_settings.service_tier
                    != updated.step_settings.service_tier;
            let mcp_inputs_changed = self.mcp_inputs_differ(&state.session_configuration, &updated);
            if mcp_inputs_changed {
                self.mark_mcp_runtime_dirty(McpRefreshReason::SessionMcpInputsChanged);
            }
            // Save new environment defaults for future turns. The running turn keeps its own.
            windows_sandbox_changed =
                state.session_configuration.windows_sandbox_level != updated.windows_sandbox_level;
            self.services
                .turn_environments
                .set_configured_thread_defaults(updated.inferred_environment_config());
            if updated.environments != state.session_configuration.environments {
                self.services
                    .turn_environments
                    .update_configured_selections(&updated.environments);
            }
            state.session_configuration = updated;
            let explicit_service_tier = updates.step_settings.service_tier.is_some();
            let retry_failed_handoff = updates.host_acceptance_in_reply
                && explicit_service_tier
                && state
                    .service_tier_acceptance
                    .as_ref()
                    .and_then(futures::future::Shared::peek)
                    .is_some_and(Result::is_err);
            if (root_service_tier_changed || retry_failed_handoff)
                && !state.shared_service_tier_pending
            {
                state.service_tier_acceptance = crate::agent::host::propagate_config_update(
                    self,
                    AgentConfigUpdate::ServiceTier(
                        state
                            .session_configuration
                            .step_settings
                            .service_tier
                            .clone(),
                    ),
                );
            }
            let host_acceptance = if root_service_tier_changed || explicit_service_tier {
                state.service_tier_acceptance.clone()
            } else {
                None
            };
            let new_config = notify_config_contributors
                .then(|| Self::build_effective_session_config(&state.session_configuration));
            let commit = SessionSettingsCommit {
                configuration: state.session_configuration.clone(),
                snapshot: state
                    .session_configuration
                    .thread_settings_snapshot(&state.session_configuration.environments),
                host_acceptance,
            };
            (
                commit,
                previous_config,
                new_config,
                refresh_network_proxy,
                mcp_inputs_changed,
                credential_masking_warning,
            )
        };
        if windows_sandbox_changed {
            crate::windows_sandbox::log_windows_sandbox_change(
                commit.configuration.codex_home.as_path(),
                commit.configuration.windows_sandbox_type,
                commit.configuration.windows_sandbox_level,
            );
        }
        self.emit_config_changed_contributors(previous_config.as_ref(), new_config.as_ref());
        if refresh_network_proxy {
            self.refresh_managed_network_proxy_for_current_permission_profile()
                .await;
        }
        if let Some(message) = credential_masking_warning {
            warn!("{message}");
            self.send_event_raw(Event {
                id: INITIAL_SUBMIT_ID.to_owned(),
                msg: EventMsg::Warning(WarningEvent {
                    message: message.to_string(),
                }),
            })
            .await;
        }
        if mcp_inputs_changed {
            self.schedule_mcp_prewarm();
        }
        Ok(Some(commit))
    }

    fn prepare_settings(
        &self,
        current: &SessionConfiguration,
        updates: &SessionSettingsUpdate,
    ) -> ConstraintResult<SessionConfiguration> {
        let mut candidate = self.apply_session_settings(current, updates)?;
        if let Some(catalog) = self.services.models_manager.refreshed_model_catalog() {
            model_catalog_settings::normalize(&mut candidate.step_settings, &catalog);
        }
        Ok(candidate)
    }

    pub(crate) async fn preview_settings(
        &self,
        updates: &SessionSettingsUpdate,
    ) -> ConstraintResult<ThreadConfigSnapshot> {
        let configuration = {
            let state = self.state.lock().await;
            self.prepare_settings(&state.session_configuration, updates)?
        };
        Ok(configuration.thread_config_snapshot(configuration.environments.clone()))
    }

    pub(crate) async fn selected_model_info(&self) -> Arc<ModelInfo> {
        let (settings, overrides) = {
            let state = self.state.lock().await;
            let config = &state.session_configuration;
            (
                Arc::clone(&config.step_settings),
                config.model_info_overrides.clone(),
            )
        };
        settings
            .resolve_model_info(self.services.models_manager.as_ref(), &overrides)
            .await
            .model
    }

    pub(crate) async fn configured_snapshot(&self) -> ThreadConfigSnapshot {
        let state = self.state.lock().await;
        let configuration = &state.session_configuration;
        configuration.thread_config_snapshot(configuration.environments.clone())
    }

    pub(crate) async fn thread_view_settings(&self) -> crate::ThreadViewSettings {
        let state = self.state.lock().await;
        let configuration = &state.session_configuration;
        let collaboration = &configuration.step_settings.collaboration_mode;
        crate::ThreadViewSettings {
            model: collaboration.model().to_string(),
            reasoning_effort: collaboration.reasoning_effort(),
            environments: configuration.environments.iter().map(Into::into).collect(),
            session_source: configuration.session_source.clone(),
        }
    }

    pub(crate) async fn thread_config_snapshot(&self) -> ThreadConfigSnapshot {
        self.resume_config_snapshot().await.0
    }

    pub(crate) async fn resume_config_snapshot(&self) -> (ThreadConfigSnapshot, Option<String>) {
        let configuration = self.state.lock().await.session_configuration.clone();
        let selected_service_tier = configuration.step_settings.service_tier.clone();
        let snapshot = self
            .effective_thread_config_snapshot(&configuration, configuration.environments.clone())
            .await;
        (snapshot, selected_service_tier)
    }

    /// Captures configured child bindings, or the active turn's bindings for legacy inheritance.
    pub(crate) async fn inherited_environment_snapshot(&self) -> TurnEnvironmentSnapshot {
        let snapshot = {
            let _state = self.state.lock().await;
            if self.features.enabled(Feature::SubagentThreadEnvironments) {
                return self.services.turn_environments.configured_snapshot_now();
            }
            self.services.turn_environments.snapshot()
        };
        snapshot.await
    }

    pub(crate) async fn configured_environment_selections(&self) -> Vec<TurnEnvironmentSelection> {
        let state = self.state.lock().await;
        state.session_configuration.environments.clone()
    }

    pub(crate) async fn thread_settings_snapshot(&self) -> ThreadSettingsSnapshot {
        let state = self.state.lock().await;
        state
            .session_configuration
            .thread_settings_snapshot(&state.session_configuration.environments)
    }

    /// Keep this guard through registration and publication to order the initial tier
    /// with settings commits from the already-running submission loop.
    pub(crate) async fn lock_pending_service_tier(
        &self,
    ) -> Option<(MutexGuard<'_, SessionState>, AgentConfigUpdate)> {
        let state = self.state.lock().await;
        if !state.shared_service_tier_pending {
            return None;
        }
        let update = AgentConfigUpdate::ServiceTier(
            state
                .session_configuration
                .step_settings
                .service_tier
                .clone(),
        );
        Some((state, update))
    }

    pub(crate) async fn restorable_thread_settings(&self) -> CodexThreadSettingsOverrides {
        let state = self.state.lock().await;
        state
            .session_configuration
            .restorable_thread_settings(state.session_configuration.environments.clone())
    }

    pub(crate) async fn set_app_server_client_info(
        &self,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> ConstraintResult<()> {
        // A new turn may supply a valid replacement for a model blocked by policy.
        // Recording its client identity must not validate the old model first.
        let configuration = &mut self.state.lock().await.session_configuration;
        if let Some(name) = app_server_client_name {
            configuration.app_server_client_name = Some(name);
        }
        if let Some(version) = app_server_client_version {
            configuration.app_server_client_version = Some(version);
        }
        Ok(())
    }

    pub(crate) async fn instruction_sources(&self) -> Vec<PathUri> {
        self.services
            .agents_md_manager
            .get_loaded()
            .await
            .as_ref()
            .map_or_else(Vec::new, |instructions| instructions.sources().collect())
    }

    #[cfg(test)]
    pub(crate) async fn set_session_startup_prewarm(
        &self,
        startup_prewarm: SessionStartupPrewarmHandle,
    ) {
        let mut state = self.state.lock().await;
        state.set_session_startup_prewarm(startup_prewarm);
    }

    pub(crate) async fn take_session_startup_prewarm(&self) -> Option<SessionStartupPrewarmHandle> {
        let mut state = self.state.lock().await;
        state.take_session_startup_prewarm()
    }

    pub(crate) async fn fork_config(
        &self,
    ) -> (
        Config,
        ThreadConfigSnapshot,
        WindowsSandboxLevel,
        TurnEnvironmentSnapshot,
        ReasoningEffortPin,
    ) {
        let (configuration, environments, mut reasoning_effort_pin) = {
            let state = self.state.lock().await;
            (
                state.session_configuration.clone(),
                self.services.turn_environments.snapshot_now(),
                state.reasoning_effort_pin.clone(),
            )
        };
        let config = Self::build_effective_session_config(&configuration);
        if !config.features.enabled(Feature::ReasoningEffortOverride) {
            let model = configuration
                .step_settings
                .resolve_model_info(
                    self.services.models_manager.as_ref(),
                    &configuration.model_info_overrides,
                )
                .await;
            if let Some(effort) = config
                .model_reasoning_effort
                .clone()
                .or_else(|| model.default_reasoning_level.clone())
            {
                // Without overrides, the parent's selected effort is its request baseline.
                reasoning_effort_pin = ReasoningEffortPin::Active {
                    model: model.slug.clone(),
                    effort: model.resolve_reasoning_effort(effort),
                };
            }
        }
        (
            config,
            self.effective_thread_config_snapshot(&configuration, environments.all_selections())
                .await,
            configuration.windows_sandbox_level,
            environments,
            reasoning_effort_pin,
        )
    }

    pub(crate) async fn thread_ready_config(
        &self,
    ) -> (Arc<Config>, HistoryInitialization, ThreadHistoryMode) {
        let state = self.state.lock().await;
        let config = &state.session_configuration;
        (
            Arc::clone(&config.original_config_do_not_use),
            self.history_initialization,
            config.history_mode,
        )
    }

    pub(crate) async fn get_config(&self) -> std::sync::Arc<Config> {
        let state = self.state.lock().await;
        state
            .session_configuration
            .original_config_do_not_use
            .clone()
    }

    pub(crate) async fn inherited_instructions(&self) -> SessionInstructions {
        self.services
            .agents_md_manager
            .inherited_instructions()
            .await
    }

    pub(crate) async fn emit_instruction_warnings(&self, warnings: Vec<String>) {
        for message in warnings {
            self.send_event_raw(Event {
                id: INITIAL_SUBMIT_ID.to_owned(),
                msg: EventMsg::Warning(WarningEvent { message }),
            })
            .await;
        }
    }

    pub(crate) async fn provider(&self) -> ModelProviderInfo {
        let state = self.state.lock().await;
        state.session_configuration.provider.info().clone()
    }

    pub(crate) async fn refresh_hooks(&self, mut config: Arc<Config>) {
        // Explicit sessions keep the managed hooks admitted at startup until shutdown.
        if self.isolation == codex_extension_api::SessionIsolation::Explicit {
            return;
        }
        loop {
            let disabled_plugin_ids = self.state.lock().await.active_disabled_plugin_ids.clone();
            let environments = self.services.turn_environments.snapshot().await;
            let hooks_config = build_hooks_config(
                config.as_ref(),
                self.isolation,
                self.services.plugins_manager.as_ref(),
                environments.single_local_environment(),
                &disabled_plugin_ids,
            )
            .await;

            let state = self.state.lock().await;
            if Arc::ptr_eq(
                &state.session_configuration.original_config_do_not_use,
                &config,
            ) && state.active_disabled_plugin_ids == disabled_plugin_ids
            {
                let hooks = self.hooks().reconfigured(hooks_config);
                self.services.hooks.store(Arc::new(hooks));
                return;
            }
            // Unrelated updates can replace the owner too. Rebuild current inputs
            // so they cannot strand a pending plugin-policy refresh.
            config = Arc::clone(&state.session_configuration.original_config_do_not_use);
        }
    }

    fn emit_config_changed_contributors(
        &self,
        previous_config: Option<&Config>,
        new_config: Option<&Config>,
    ) {
        let (Some(previous_config), Some(new_config)) = (previous_config, new_config) else {
            return;
        };
        if previous_config == new_config {
            return;
        }
        for contributor in self.services.extensions.config_contributors() {
            contributor.on_config_changed(
                &self.services.session_extension_data,
                &self.services.thread_extension_data,
                previous_config,
                new_config,
            );
        }
    }

    pub(crate) async fn reload_user_config_layer(&self) {
        // Refresh layer-backed runtime state for an existing session, including enabled plugin,
        // skill, hook, and MCP feature state. Other feature gates and legacy notify settings
        // remain session-static.
        //
        // Prefer `refresh_runtime_config()` when the host can already provide a materialized
        // config snapshot. This file-based path exists for legacy local reload flows.
        // Retry from the current owner if another publication wins while files are read.
        loop {
            let (expected_config, config_toml_paths) = {
                let state = self.state.lock().await;
                let config = Arc::clone(&state.session_configuration.original_config_do_not_use);
                let user_config_paths = config
                    .config_layer_stack
                    .all_layers_low_to_high()
                    .filter_map(|layer| match &layer.name {
                        ConfigLayerSource::User { file, .. } => Some(file.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let paths = if user_config_paths.is_empty() {
                    vec![
                        state
                            .session_configuration
                            .codex_home
                            .join(CONFIG_TOML_FILE),
                    ]
                } else {
                    user_config_paths
                };
                (config, paths)
            };

            let mut reloaded_user_configs = Vec::with_capacity(config_toml_paths.len());
            for config_toml_path in config_toml_paths {
                let user_config = match std::fs::read_to_string(&config_toml_path) {
                    Ok(contents) => match toml::from_str::<toml::Value>(&contents) {
                        Ok(config) => config,
                        Err(err) => {
                            warn!("failed to parse user config while reloading layer: {err}");
                            return;
                        }
                    },
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        toml::Value::Table(Default::default())
                    }
                    Err(err) => {
                        warn!("failed to read user config while reloading layer: {err}");
                        return;
                    }
                };
                let Some(config_dir) = config_toml_path.parent() else {
                    warn!("user config path has no parent directory");
                    return;
                };
                let user_config = match codex_config::loader::resolve_relative_paths_in_config_toml(
                    user_config,
                    &config_dir,
                ) {
                    Ok(config) => config,
                    Err(err) => {
                        warn!("failed to resolve paths while reloading user config: {err}");
                        return;
                    }
                };
                reloaded_user_configs.push((config_toml_path, user_config));
            }

            let mut next_config = expected_config.as_ref().clone();
            for (config_toml_path, user_config) in reloaded_user_configs {
                let config_layer_stack = match next_config
                    .config_layer_stack
                    .with_user_config(&config_toml_path, user_config)
                {
                    Ok(config_layer_stack) => config_layer_stack,
                    Err(err) => {
                        warn!("failed to validate user config while reloading layer: {err}");
                        return;
                    }
                };
                next_config.config_layer_stack = config_layer_stack;
            }
            match self
                .refresh_config(
                    expected_config,
                    next_config,
                    crate::config::RuntimeConfigRefresh::UserFiles,
                )
                .await
            {
                crate::ConfigRefreshOutcome::Stale => continue,
                crate::ConfigRefreshOutcome::Published | crate::ConfigRefreshOutcome::Rejected => {
                    return;
                }
            }
        }
    }

    /// Record a terminal CodexErr before the app-server completion notification is reduced.
    pub(crate) fn track_turn_codex_error(&self, turn_context: &TurnContext, error: &CodexErr) {
        self.services
            .analytics_events_client
            .track_turn_codex_error(TurnCodexErrorFact::from_codex_err(
                self.thread_id.to_string(),
                turn_context.sub_id.clone(),
                error,
            ));
    }

    /// Returns the reviewer pool installed by the Guardian extension.
    pub(crate) fn guardian_review_session(&self) -> Option<Arc<GuardianReviewSessionManager>> {
        self.services
            .thread_extension_data
            .get::<GuardianReviewSessionManager>()
    }

    pub(crate) async fn is_private_guardian_reviewer(&self) -> bool {
        self.state
            .lock()
            .await
            .session_configuration
            .trusted_guardian_reviewer
    }

    pub(crate) async fn emit_turn_started(&self, turn_context: &TurnContext, turn_kind: TurnKind) {
        let event = TurnStartedEvent {
            turn_attribution: (turn_kind == TurnKind::Regular).then(|| turn_context.attribution()),
            turn_id: turn_context.sub_id.clone(),
            client_turn_id: turn_context.client_turn_id.clone(),
            root_turn_id: Some(turn_context.root_turn_id()),
            trace_id: turn_context.trace_id.clone(),
            started_at: turn_context.turn_timing_state.started_at_unix_secs().await,
            model_context_window: turn_context.model_context_window(),
            collaboration_mode_kind: turn_context.mode(),
        };
        self.send_event(turn_context, EventMsg::TurnStarted(event))
            .await;
    }

    /// Persist durable events to rollout and send events to clients.
    pub(crate) async fn send_event(&self, turn_context: &TurnContext, msg: EventMsg) {
        if let EventMsg::McpToolCallProgress(mut progress) = msg {
            if self.tx_event.len() >= MCP_PROGRESS_BACKLOG_LIMIT {
                return;
            }
            // Progress is transient. Polling must not wait on history writes.
            // Inline review forwards the delegate's tool items under the parent turn.
            progress.turn_id.clone_from(&turn_context.sub_id);
            self.deliver_event_raw(Event {
                id: turn_context.sub_id.clone(),
                msg: EventMsg::McpToolCallProgress(progress),
            })
            .await;
            return;
        }
        crate::agent::turn_metrics::record_terminal_event(turn_context, &msg);
        if let Some((item_id, started_at_ms)) = msg.guardian_command_start() {
            // The client can see the command before execution. Keep its first start
            // for the canonical lifecycle events that will be saved in history.
            turn_context
                .turn_timing_state
                .record_item_started(item_id.to_owned(), started_at_ms)
                .await;
        }
        let mut metadata = if let EventMsg::TurnComplete(completed) = &msg
            && completed.error.is_some()
            && let Some(rejected) = turn_context.extension_data.remove::<RejectedAudioFileIds>()
        {
            let file_ids = Arc::unwrap_or_clone(rejected).0;
            self.state
                .lock()
                .await
                .history
                .extend_rejected_audio_file_ids(file_ids.iter().cloned());
            Some(RolloutEventMetadata {
                rejected_audio_file_ids: file_ids,
                ..Default::default()
            })
        } else {
            None
        };
        apply_mcp_argument_policy(&turn_context.config.features, &msg, &mut metadata);
        if let EventMsg::Error(error) = &msg
            && error
                .codex_error_info
                .as_ref()
                .is_some_and(CodexErrorInfo::affects_turn_status)
        {
            turn_context
                .terminal_error
                .lock()
                .await
                .replace(error.clone());
        }
        let legacy_source = msg.clone();
        self.services
            .rollout_thread_trace
            .record_codex_turn_event(&turn_context.sub_id, &legacy_source);
        self.services
            .rollout_thread_trace
            .record_tool_call_event(turn_context.sub_id.clone(), &legacy_source);
        let event = Event {
            id: turn_context.sub_id.clone(),
            msg,
        };
        // Private reviewers have no app-server listener; publicly resumed Guardian threads do.
        if matches!(
            &turn_context.session_source,
            SessionSource::SubAgent(SubAgentSource::Other(name))
                if name == crate::guardian::GUARDIAN_REVIEWER_NAME
        ) && self.services.analytics_events_client.is_enabled()
            && turn_context.parent_thread_id.is_some()
            && self
                .state
                .lock()
                .await
                .session_configuration
                .trusted_guardian_reviewer
        {
            self.services
                .analytics_events_client
                .track_guardian_session_event(self.thread_id, &event);
        }
        let timing = &turn_context.turn_timing_state;
        if let Some(matched) =
            timing.match_published_assistant_text(&turn_context.sub_id, &legacy_source)
        {
            let observation = Box::pin(self.send_event_raw_with_persistence(
                event,
                /*persist*/ true,
                metadata,
                || matched.capture(timing, self.thread_id, &turn_context.sub_id),
            ))
            .await;
            if let Some(observation) = observation {
                matched.deliver(observation);
            }
        } else {
            Box::pin(self.send_event_raw_with_persistence(
                event,
                /*persist*/ true,
                metadata,
                || (),
            ))
            .await;
        }
        self.maybe_publish_terminal_agent_result(turn_context, &legacy_source)
            .await;
        self.maybe_mirror_event_text_to_realtime(&legacy_source)
            .await;
        self.maybe_clear_realtime_handoff_for_event(&legacy_source)
            .await;

        let show_raw_agent_reasoning = self.show_raw_agent_reasoning();
        for legacy in legacy_source.as_legacy_events(show_raw_agent_reasoning) {
            self.services
                .rollout_thread_trace
                .record_tool_call_event(turn_context.sub_id.clone(), &legacy);
            let legacy_event = Event {
                id: turn_context.sub_id.clone(),
                msg: legacy,
            };
            self.send_event_raw(legacy_event).await;
        }
    }

    /// Classifies terminal results for native parent delivery and opted-in hosts.
    async fn maybe_publish_terminal_agent_result(
        &self,
        turn_context: &TurnContext,
        msg: &EventMsg,
    ) {
        if !matches!(msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)) {
            return;
        }

        let notify_native_parent = turn_context.multi_agent_version.uses_v2_runtime()
            && matches!(
                &turn_context.session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    agent_path: Some(_),
                    ..
                })
            );
        let reporter = self
            .outcome_reporting
            .as_ref()
            .and_then(|reporting| reporting.reporter.as_ref());
        if !notify_native_parent && reporter.is_none() {
            return;
        }

        let terminal_error_message = {
            let mut terminal_error = turn_context.terminal_error.lock().await;
            if notify_native_parent {
                terminal_error.take().map(|error| error.message)
            } else {
                terminal_error.as_ref().map(|error| error.message.clone())
            }
        };
        let mut error_info = None;
        let status = match terminal_error_message {
            Some(message) => {
                let status = AgentStatus::Errored(message);
                if notify_native_parent {
                    self.agent_status.send_replace(status.clone());
                }
                status
            }
            None => {
                if let EventMsg::TurnAborted(event) = msg
                    && event.reason == TurnAbortReason::Interrupted
                    && let Some(error) = &event.error
                    && error.codex_error_info == Some(CodexErrorInfo::TooManyDenials)
                {
                    // Report the safety stop to the parent without changing the child's
                    // interrupted status or notifying for ordinary interruptions.
                    error_info = error.codex_error_info.clone();
                    AgentStatus::Errored(error.message.clone())
                } else {
                    let Some(status) = agent_status_from_event(msg) else {
                        return;
                    };
                    status
                }
            }
        };
        if !is_final(&status) {
            return;
        }
        // A standalone compaction completes a turn without answering the parent.
        if matches!(status, AgentStatus::Completed(_))
            && turn_context
                .extension_data
                .get::<StandaloneCompaction>()
                .is_some()
        {
            return;
        }

        let outcome = AgentTurnOutcome {
            thread_id: self.thread_id,
            turn_id: turn_context.sub_id.clone(),
            source: turn_context.session_source.clone(),
            parent_turn_id: turn_context.turn_metadata_state.parent_turn_id(),
            initiating_agent_path: turn_context
                .turn_metadata_state
                .initiating_agent_path()
                .cloned(),
            status,
            error_info,
        };
        let host_outcome = if notify_native_parent {
            let host_outcome = reporter.is_some().then(|| outcome.clone());
            let sampling = &turn_context.turn_metadata_state.sampling;
            let completed_response_id = match (&outcome.status, turn_context.multi_agent_version) {
                (AgentStatus::Completed(_), MultiAgentVersion::V2) => {
                    sampling.completed_response_id()
                }
                _ => None,
            };
            self.services
                .agent_control
                .turn_finished(
                    outcome,
                    turn_context.multi_agent_version,
                    completed_response_id,
                    &self.services.rollout_thread_trace,
                )
                .await;
            host_outcome
        } else {
            Some(outcome)
        };
        if let Some((reporter, outcome)) = reporter.zip(host_outcome) {
            reporter.report(outcome).await;
        }
    }

    async fn maybe_mirror_event_text_to_realtime(&self, msg: &EventMsg) {
        if self.conversation.running_state().await.is_none() {
            return;
        }
        match msg {
            EventMsg::ItemStarted(event) => {
                if let TurnItem::AgentMessage(item) = &event.item {
                    self.conversation
                        .register_handoff_stream_item(
                            item.id.clone(),
                            item.phase.clone(),
                            item.source_text(),
                        )
                        .await;
                }
                return;
            }
            EventMsg::AgentMessageContentDelta(event) => {
                if let Err(err) = self
                    .conversation
                    .stream_handoff_delta(&event.item_id, event.delta.clone())
                    .await
                {
                    debug!("failed to stream event text to realtime conversation: {err}");
                }
                return;
            }
            EventMsg::ItemCompleted(event) => {
                if let TurnItem::AgentMessage(item) = &event.item
                    && self.conversation.finish_handoff_stream_item(&item.id).await
                {
                    return;
                }
            }
            _ => {}
        }
        let result = match realtime_text_for_event(msg) {
            Some(RealtimeEventText::Handoff(text, phase)) => {
                self.conversation.handoff_out(text, phase).await
            }
            Some(RealtimeEventText::QuietReasoning(text)) => {
                self.conversation.send_reasoning_status(&text).await
            }
            None => return,
        };
        if let Err(err) = result {
            debug!("failed to mirror event text to realtime conversation: {err}");
        }
    }

    async fn maybe_clear_realtime_handoff_for_event(&self, msg: &EventMsg) {
        if !matches!(msg, EventMsg::TurnComplete(_)) {
            return;
        }
        if let Err(err) = self.conversation.handoff_complete().await {
            debug!("failed to finalize realtime handoff output: {err}");
        }
        self.conversation.clear_active_handoff().await;
    }

    pub(crate) async fn send_event_raw(&self, event: Event) {
        // Keep event persistence out of callers' stack frames.
        Box::pin(self.send_event_raw_with_persistence(
            event,
            /*persist*/ true,
            /*metadata*/ None,
            || (),
        ))
        .await;
    }

    /// Delivers an event without creating a local rollout for a thread that has not materialized.
    pub(crate) async fn send_event_raw_without_materializing_rollout(&self, event: Event) {
        let persist = match self.current_rollout_path().await {
            Ok(Some(path)) => codex_rollout::existing_rollout_path(&path).await.is_some(),
            Ok(None) => true,
            Err(err) => {
                warn!("failed to check whether thread persistence is materialized: {err}");
                true
            }
        };
        self.send_event_raw_with_persistence(event, persist, /*metadata*/ None, || ())
            .await;
    }

    async fn send_event_raw_with_persistence<T>(
        &self,
        event: Event,
        persist: bool,
        metadata: Option<RolloutEventMetadata>,
        at_publication: impl FnOnce() -> T,
    ) -> T {
        let private_completion = match &event.msg {
            EventMsg::TurnComplete(completion)
                if persist && self.is_private_guardian_reviewer().await =>
            {
                Some(completion)
            }
            _ => None,
        };
        // Keep realtime reduction, canonical append, and delivery in the same order.
        // This lock must not acquire SessionState or ActiveTurn: event producers can
        // already hold those locks. Host presentation policies are synchronous.
        let mut realtime_history = match &self.realtime_history {
            Some(history) => {
                let history = history.lock().await;
                history.should_observe(&event.msg).then_some(history)
            }
            None => None,
        };
        self.services.mcp_runtime.observe_event(&event.msg);
        let (before_event, after_event) = match realtime_history.as_mut() {
            Some(history) => {
                let effects = history.observe(&event.msg);
                match effects.order {
                    RealtimeEventOrder::BeforeEvent => (Some(effects), None),
                    RealtimeEventOrder::AfterEvent => (None, Some(effects)),
                }
            }
            None => (None, None),
        };
        if let Some(effects) = before_event
            && let Err(error) = self.send_realtime_history_effects(&event.id, effects).await
        {
            warn!("failed to persist realtime history: {error}");
        }
        // Persist the event into rollout storage; the store applies its persistence policy.
        let appended = persist
            && self
                .persist_rollout_items(&[RolloutItem::EventMsg {
                    event: event.msg.clone(),
                    metadata,
                }])
                .await;
        self.services
            .rollout_thread_trace
            .record_protocol_event(&event.msg);
        if let Some(effects) = after_event
            && let Err(error) = self.send_realtime_history_effects(&event.id, effects).await
        {
            warn!("failed to persist realtime history: {error}");
        }
        if let Some(completion) = private_completion
            && let Some(thread) = self.live_thread()
        {
            let started = std::time::Instant::now();
            // Bound the wait for queue space, including any deferred metadata. Dropping
            // the request before flushing leaves accepted writes with the ordered writer.
            const ADMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
            let (accepted, path) = if appended
                && completion.error.is_none()
                && !self.services.thread_store.as_any().is::<LocalThreadStore>()
            {
                match tokio::time::timeout(
                    ADMISSION_TIMEOUT,
                    thread.persist(PersistContext::PrivateGuardianCompletion),
                )
                .await
                {
                    Ok(Ok(())) => (true, "background_request_accepted"),
                    Ok(Err(err)) => {
                        warn!("failed to checkpoint completed Guardian review: {err}");
                        (false, "fallback_flush")
                    }
                    Err(_) => (false, "timeout_flush"),
                }
            } else {
                // A full local flush also applies deferred SQLite metadata on NFS.
                (false, "flush")
            };
            if !accepted && let Err(err) = thread.flush().await {
                warn!("failed to flush completed Guardian review: {err}");
            }
            let elapsed = started.elapsed();
            tracing::Span::current().record("codex.turn.guardian_completion", path);
            if let Some(metrics) = codex_otel::global() {
                let _ = metrics.record_duration_seconds_with_description(
                    "codex.guardian.completion_wait_seconds",
                    "Time waiting for a private Guardian checkpoint or flush before delivery.",
                    elapsed,
                    &[("path", path)],
                );
            }
        }
        // Freeze timing after awaited preparation. Host predicates and observers
        // run in the caller, outside both the history and timing locks.
        let captured = at_publication();
        self.deliver_event_raw(event).await;
        captured
    }

    pub(crate) async fn deliver_event_raw(&self, event: Event) {
        if let Some(parent_tx) = self.parent_observer_event_tx.get() {
            let forwarded = match &event.msg {
                EventMsg::RawResponseItem(item) => {
                    Some(PrivateSessionEventPayload::RecordedItem(item.clone()))
                }
                EventMsg::TurnAborted(aborted) => {
                    Some(PrivateSessionEventPayload::TurnAborted(aborted.clone()))
                }
                _ => None,
            };
            if let Some(forwarded) = forwarded {
                // Queue observer events before the private consumer can finish the review.
                // They bypass the parent's history and retain the reviewer's identity.
                let _ = parent_tx
                    .send(Event {
                        id: event.id.clone(),
                        msg: EventMsg::PrivateSessionEvent(PrivateSessionEvent {
                            thread_id: self.thread_id,
                            event: forwarded,
                        }),
                    })
                    .await;
            }
        }
        // Record the last known agent status.
        if let Some(status) = agent_status_from_event(&event.msg) {
            self.agent_status.send_replace(status);
        }
        if let Err(e) = self.tx_event.send(event).await {
            debug!("dropping event because channel is closed: {e}");
        }
    }

    pub(crate) async fn emit_turn_item_started(&self, turn_context: &TurnContext, item: &TurnItem) {
        let event = self
            .prepare_item_started(turn_context, item.clone(), now_unix_timestamp_ms())
            .await;
        self.send_event(turn_context, EventMsg::ItemStarted(event))
            .await;
    }

    async fn prepare_item_started(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
        started_at_ms: i64,
    ) -> ItemStartedEvent {
        let started_at_ms = turn_context
            .turn_timing_state
            .record_item_started(item.id(), started_at_ms)
            .await;
        ItemStartedEvent {
            thread_id: self.thread_id,
            turn_id: turn_context.sub_id.clone(),
            item,
            started_at_ms,
        }
    }

    pub(crate) async fn emit_turn_item_completed(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
    ) {
        self.emit_turn_item_completed_with_metadata(
            turn_context,
            item,
            /*content_token_count*/ None,
            /*user_input_extension_data*/ None,
            /*rendering*/ None,
        )
        .await;
    }

    pub(crate) async fn emit_turn_item_completed_with_metadata(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
        content_token_count: Option<u64>,
        user_input_extension_data: Option<&BTreeMap<String, Value>>,
        rendering: Option<(&AgentMessageRenderer, &CancellationToken)>,
    ) {
        let mut event = self
            .prepare_item_completed(
                turn_context,
                item,
                content_token_count,
                user_input_extension_data,
            )
            .await;
        if let TurnItem::AgentMessage(message) = &mut event.item
            && let Some((renderer, cancellation)) = rendering
        {
            message.rendering = cancellation
                .run_until_cancelled((renderer.render)(message))
                .await
                .flatten()
                .map(Arc::new);
        }
        self.send_event(turn_context, EventMsg::ItemCompleted(event))
            .await;
    }

    async fn prepare_item_completed(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
        content_token_count: Option<u64>,
        user_input_extension_data: Option<&BTreeMap<String, Value>>,
    ) -> ItemCompletedEvent {
        record_turn_ttfm_metric(turn_context, &item).await;
        for contributor in self.services.extensions.turn_lifecycle_contributors() {
            contributor
                .on_item_completed_with_metadata(
                    &self.services.thread_extension_data,
                    turn_context.extension_data.as_ref(),
                    &item,
                    user_input_extension_data,
                )
                .await;
        }
        let completed_at_ms = now_unix_timestamp_ms();
        let item_id = item.id();
        let started_at_ms = turn_context
            .turn_timing_state
            .take_item_started(&item_id)
            .await
            .unwrap_or_else(|| {
                warn!(
                    thread_id = %self.thread_id,
                    turn_id = %turn_context.sub_id,
                    item_id = %item_id,
                    "item completed without a recorded start timestamp"
                );
                completed_at_ms
            });
        ItemCompletedEvent {
            thread_id: self.thread_id,
            turn_id: turn_context.sub_id.clone(),
            item,
            content_token_count,
            started_at_ms: Some(started_at_ms),
            completed_at_ms,
        }
    }

    /// Adds an execpolicy amendment to both the in-memory and on-disk policies so future
    /// commands can use the newly approved prefix.
    pub(crate) async fn persist_execpolicy_amendment(
        &self,
        amendment: &ExecPolicyAmendment,
    ) -> Result<(), ExecPolicyUpdateError> {
        let codex_home = self
            .state
            .lock()
            .await
            .session_configuration
            .codex_home()
            .clone();

        self.services
            .exec_policy
            .append_amendment_and_update(&codex_home, amendment)
            .await?;

        Ok(())
    }

    pub(crate) async fn turn_context_for_sub_id(&self, sub_id: &str) -> Option<Arc<TurnContext>> {
        let active = self.active_turn.lock().await;
        active
            .as_ref()
            .and_then(ActiveTurn::running)
            .filter(|running| running.turn_context.sub_id == sub_id)
            .map(|running| Arc::clone(&running.turn_context))
    }

    async fn active_turn_context_and_cancellation_token(
        &self,
    ) -> Option<(Arc<TurnContext>, CancellationToken)> {
        let active = self.active_turn.lock().await;
        let running = active.as_ref()?.running()?;
        Some((
            Arc::clone(&running.turn_context),
            running.cancellation_token.child_token(),
        ))
    }

    pub(crate) async fn persist_network_policy_amendment(
        &self,
        amendment: &NetworkPolicyAmendment,
        network_approval_context: &NetworkApprovalContext,
        on_policy_applied: impl FnOnce() + Send,
    ) -> anyhow::Result<()> {
        let _refresh_guard = self
            .managed_network_proxy_refresh_lock
            .acquire()
            .await
            .map_err(|_| anyhow::anyhow!("managed network proxy refresh semaphore closed"))?;
        let host =
            Self::validated_network_policy_amendment_host(amendment, network_approval_context)?;
        let codex_home = self
            .state
            .lock()
            .await
            .session_configuration
            .codex_home()
            .clone();
        let started_proxy = self.services.network_proxy.load_full();
        let proxy = started_proxy.as_deref().map(StartedNetworkProxy::proxy);
        self.services
            .exec_policy
            .apply_network_rule_and_persist(
                &codex_home,
                &host,
                amendment,
                network_approval_context,
                proxy.as_ref(),
                on_policy_applied,
            )
            .await
    }

    fn validated_network_policy_amendment_host(
        amendment: &NetworkPolicyAmendment,
        network_approval_context: &NetworkApprovalContext,
    ) -> anyhow::Result<String> {
        let approved_host = normalize_host(&network_approval_context.host);
        let amendment_host = normalize_host(&amendment.host);
        if amendment_host != approved_host {
            return Err(anyhow::anyhow!(
                "network policy amendment host '{}' does not match approved host '{}'",
                amendment.host,
                network_approval_context.host
            ));
        }
        Ok(approved_host)
    }

    pub(crate) async fn record_network_policy_amendment_message(
        &self,
        sub_id: &str,
        amendment: &NetworkPolicyAmendment,
    ) {
        let message: ResponseItem = ContextualUserFragment::into(NetworkRuleSaved::new(amendment));
        let turn_context = self.turn_context_for_sub_id(sub_id).await;
        self.inject_no_new_turn(vec![message], turn_context.as_deref())
            .await;
    }

    fn user_wait_timing_owner(
        &self,
        turn_context: &TurnContext,
        call_id: Option<&str>,
    ) -> Option<Arc<codex_direct_tool_timing::ToolTimingGuard>> {
        if !turn_context
            .config
            .features
            .enabled(Feature::CriticalPathTiming)
        {
            return None;
        }
        // Retain the invocation identity before request preparation can suspend.
        call_id.and_then(|call_id| {
            turn_context
                .turn_timing_state
                .direct_tool_timings
                .owner_for_turn(call_id, &turn_context.sub_id)
        })
    }

    fn start_user_wait_timing(
        &self,
        turn_context: &TurnContext,
        owner: Option<&codex_direct_tool_timing::ToolTimingGuard>,
    ) -> Option<codex_direct_tool_timing::ToolBlockingTimingGuard> {
        let timing = owner.and_then(codex_direct_tool_timing::ToolTimingGuard::start_user_wait);
        if timing.is_none()
            && turn_context
                .config
                .features
                .enabled(Feature::CriticalPathTiming)
        {
            turn_context
                .turn_timing_state
                .invalidate_critical_path(&[IncompleteReason::UnattributedUserWait]);
        }
        timing
    }

    /// Keep tool results paused and attribute a queued network prompt to its triggering call.
    pub(crate) fn hold_queued_network_approval(
        &self,
        turn: &TurnContext,
        call_id: Option<&str>,
    ) -> (
        crate::elicitation::ElicitationRegistration,
        Option<codex_direct_tool_timing::ToolBlockingTimingGuard>,
    ) {
        let owner = self.user_wait_timing_owner(turn, call_id);
        (
            self.services.elicitations.register(),
            self.start_user_wait_timing(turn, owner.as_deref()),
        )
    }

    /// Emit an exec approval request event and await the user's decision.
    ///
    /// The request is keyed by `call_id` + `approval_id` so matching responses
    /// are delivered to the correct in-flight turn. If the pending approval is
    /// cleared before a response arrives, treat it as an abort so interrupted
    /// turns do not continue on a synthetic denial.
    ///
    /// Note that if `available_decisions` is `None`, then the other fields will
    /// be used to derive the available decisions via
    /// [ExecApprovalRequestEvent::default_available_decisions].
    #[allow(clippy::too_many_arguments)]
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn request_command_approval(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        kind: ExecApprovalKind,
        model_context: ModelInvocationContext,
        call_id: String,
        timing_call_id: Option<&str>,
        approval_id: Option<String>,
        environment_id: Option<String>,
        command: Vec<String>,
        cwd: PathUri,
        reason: Option<String>,
        network_approval: Option<(NetworkApprovalContext, NetworkApprovalTurn)>,
        proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
        additional_permissions: Option<AdditionalPermissionProfile>,
        available_decisions: Option<Vec<ReviewDecision>>,
        command_environment: Option<&TurnEnvironment>,
        mut command_approval: Option<&mut command_approval::CommandApproval>,
    ) -> ReviewDecision {
        let (network_approval_context, turn_binding) = network_approval.unzip();
        let user_wait_owner = self.user_wait_timing_owner(turn_context, timing_call_id);
        let elicitations = &self.services.elicitations;
        let _delivery = elicitations.tool_results.register();
        let pause_timeouts = || elicitations.command_timeouts.register();
        // An approval for a running process (e.g. network access) can block it
        // throughout the request. A proposed command only needs the prompt's pause.
        let proposing_command = command_approval.is_some();
        let _execution_pause = (!proposing_command).then(pause_timeouts);
        // Retries, managed approvals, subcommands and stdin writes use a
        // separate callback ID while retaining the command's call ID.
        let effective_approval_id = approval_id.clone().unwrap_or_else(|| call_id.clone());
        let parsed_cmd = parse_command(&command);
        let proposed_network_policy_amendments = network_approval_context.as_ref().map(|context| {
            vec![
                NetworkPolicyAmendment {
                    host: context.host.clone(),
                    action: NetworkPolicyRuleAction::Allow,
                },
                NetworkPolicyAmendment {
                    host: context.host.clone(),
                    action: NetworkPolicyRuleAction::Deny,
                },
            ]
        });
        let available_decisions = available_decisions.unwrap_or_else(|| {
            ExecApprovalRequestEvent::default_available_decisions(
                network_approval_context.as_ref(),
                proposed_execpolicy_amendment.as_ref(),
                proposed_network_policy_amendments.as_deref(),
                additional_permissions.as_ref(),
            )
        });
        let plugin_attribution = if let Some(environment) =
            command_environment.filter(|env| env.environment().is_remote())
        {
            turn_context
                .plugin_attribution_for_remote_approval(&command, &cwd, environment)
                .await
        } else {
            cwd.to_abs_path()
                .ok()
                .and_then(|cwd| turn_context.plugin_attribution_for_command(&command, &cwd))
        };
        let (plugin_id, script_path) = plugin_attribution
            .as_ref()
            .map(PluginCommandAttribution::serialized_fields)
            .unzip();
        let request = ExecApprovalRequestEvent {
            model_context: Some(model_context),
            kind,
            call_id,
            plugin_id,
            script_path,
            approval_id,
            turn_id: turn_context.sub_id.clone(),
            environment_id,
            started_at_ms: now_unix_timestamp_ms(),
            command,
            cwd: cwd.clone().into(),
            reason,
            network_approval_context,
            proposed_execpolicy_amendment,
            proposed_network_policy_amendments,
            additional_permissions,
            available_decisions: Some(available_decisions),
            parsed_cmd,
        };
        // The pending approval owns the proposal during review. An accepted
        // reply transfers it back to the invocation for setup and sandbox retries.
        let mut command = command_approval
            .as_deref_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        let serving_turn = if proposing_command && request.starts_command() {
            let Some(state) = self
                .active_turn
                .lock()
                .await
                .as_ref()
                .map(|turn| Arc::clone(&turn.turn_state))
            else {
                return ReviewDecision::Abort;
            };
            if command
                .start(self, turn_context, &request, cwd)
                .await
                .is_err()
            {
                return ReviewDecision::Abort;
            }
            Some(state)
        } else {
            None
        };
        // Add the tx_approve callback to the map before sending the request.
        let (tx_approve, rx_approve) = oneshot::channel();
        let (prev_entry, mut prompt) = {
            let mut active = self.active_turn.lock().await;
            // The proxy reviews with the active turn's settings. A sandbox retry
            // keeps its originating step's settings even after a background cell yields.
            if let Some(binding) = turn_binding
                && active
                    .as_ref()
                    .and_then(ActiveTurn::running)
                    .is_none_or(|running| {
                        binding == NetworkApprovalTurn::Originating
                            && !running.turn_context.same_execution(turn_context)
                    })
            {
                return ReviewDecision::Abort;
            }
            match active.as_mut() {
                Some(at) => {
                    // Publishing item/started can outlive the turn servicing this prompt.
                    if serving_turn.is_some_and(|state| !Arc::ptr_eq(&state, &at.turn_state)) {
                        return ReviewDecision::Abort;
                    }
                    let mut ts = at.turn_state.lock().await;
                    let prev = ts.insert_pending_approval(
                        effective_approval_id.clone(),
                        PendingApproval {
                            sender: tx_approve,
                            kind,
                            turn_id: turn_context.sub_id.clone(),
                            execution: Arc::downgrade(&turn_context.extension_data),
                            command,
                        },
                        proposing_command.then(pause_timeouts),
                    );
                    let prompt = ts.track_prompt(
                        request
                            .network_approval_context
                            .as_ref()
                            .map(|_| &self.tx_event),
                        rx_approve,
                        &turn_context.sub_id,
                        &effective_approval_id,
                    );
                    (prev, prompt)
                }
                // Without an active turn there is no owner to receive a reply.
                None => return ReviewDecision::Abort,
            }
        };
        if prev_entry.is_some() {
            warn!("Overwriting existing pending approval for call_id: {effective_approval_id}");
        }

        let _user_wait = self.start_user_wait_timing(turn_context, user_wait_owner.as_deref());
        self.send_event(turn_context, EventMsg::ExecApprovalRequest(request))
            .await;
        let Ok((decision, command)) = (&mut prompt.reply).await else {
            return ReviewDecision::Abort;
        };
        if let Some(owner) = command_approval {
            *owner = command;
        }
        decision
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn request_patch_approval(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        changes: HashMap<String, FileChange>,
        environment_cwd: Option<codex_utils_path_uri::RegisteredPath>,
        reason: Option<String>,
        grant_root: Option<PathBuf>,
    ) -> ReviewDecision {
        let user_wait_owner = self.user_wait_timing_owner(turn_context, Some(&call_id));
        let _elicitation = self.services.elicitations.register();
        // Add the tx_approve callback to the map before sending the request.
        let (tx_approve, rx_approve) = oneshot::channel();
        let approval_id = call_id.clone();
        let prev_entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.insert_pending_approval(
                        approval_id.clone(),
                        PendingApproval {
                            sender: tx_approve,
                            kind: ExecApprovalKind::Command,
                            turn_id: turn_context.sub_id.clone(),
                            execution: Arc::downgrade(&turn_context.extension_data),
                            command: Default::default(),
                        },
                        /*timeout_pause*/ None,
                    )
                }
                None => None,
            }
        };
        if prev_entry.is_some() {
            warn!("Overwriting existing pending approval for call_id: {approval_id}");
        }

        let event = EventMsg::ApplyPatchApprovalRequest(ApplyPatchApprovalRequestEvent {
            call_id,
            turn_id: turn_context.sub_id.clone(),
            started_at_ms: now_unix_timestamp_ms(),
            changes,
            environment_cwd,
            reason,
            grant_root,
        });
        let _user_wait = self.start_user_wait_timing(turn_context, user_wait_owner.as_deref());
        self.send_event(turn_context, event).await;
        rx_approve
            .await
            .map(|(decision, _)| decision)
            .unwrap_or(ReviewDecision::Abort)
    }

    pub(crate) async fn request_permissions_for_environment(
        self: &Arc<Self>,
        step_context: &Arc<StepContext>,
        call_id: String,
        request: PreparedPermissionRequest,
        cancellation_token: CancellationToken,
    ) -> Option<RequestPermissionsResponse> {
        let turn_context = &step_context.turn;
        let user_wait_owner = self.user_wait_timing_owner(turn_context, Some(&call_id));
        let approval_policy = step_context.settings.approval_policy();
        let Some(environment) = step_context
            .environments
            .turn_environments()
            .find(|candidate| candidate.selection.environment_id == request.environment_id)
            .cloned()
        else {
            return Some(RequestPermissionsResponse {
                permissions: RequestPermissionProfile::default(),
                scope: PermissionGrantScope::Turn,
                strict_auto_review: false,
            });
        };
        let cwd = environment.cwd();
        match approval_policy {
            AskForApproval::Never => {
                return Some(RequestPermissionsResponse {
                    permissions: RequestPermissionProfile::default(),
                    scope: PermissionGrantScope::Turn,
                    strict_auto_review: false,
                });
            }
            AskForApproval::Granular(granular_config)
                if !granular_config.allows_request_permissions() =>
            {
                return Some(RequestPermissionsResponse {
                    permissions: RequestPermissionProfile::default(),
                    scope: PermissionGrantScope::Turn,
                    strict_auto_review: false,
                });
            }
            AskForApproval::OnRequest
            | AskForApproval::UnlessTrusted
            | AskForApproval::Granular(_) => {}
        }

        let action = request.approval_action(&call_id, &turn_context.sub_id);
        let requested_permissions = request.permissions;
        let sandbox_context = environment.sandbox_context(/*additional_permissions*/ None);
        let context = sandbox_context.policy_context();
        {
            let approval_context = ApprovalContext {
                exec_requirement: None,
                review_context: crate::guardian::GuardianReviewContext::from(step_context),
                cancellation_token: Some(cancellation_token.clone()),
                call_id: call_id.clone(),
                tool_name: ToolName::plain("request_permissions"),
                strict_auto_review: false,
                approval_reason: None,
                retry_reason: None,
                network_approval_context: None,
            };
            let decision = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return None,
                decision = self.request_guardian_approval(
                    action,
                    &approval_context,
                ) => decision,
            };
            if let Some(decision) = decision {
                let (permissions, scope) = match decision {
                    ReviewDecision::Approved
                    | ReviewDecision::ApprovedExecpolicyAmendment { .. }
                    | ReviewDecision::NetworkPolicyAmendment {
                        network_policy_amendment:
                            NetworkPolicyAmendment {
                                action: NetworkPolicyRuleAction::Allow,
                                ..
                            },
                    } => (requested_permissions.clone(), PermissionGrantScope::Turn),
                    ReviewDecision::ApprovedForSession => {
                        (requested_permissions.clone(), PermissionGrantScope::Session)
                    }
                    ReviewDecision::ApprovedMcpPolicyAmendment
                    | ReviewDecision::NetworkPolicyAmendment {
                        network_policy_amendment:
                            NetworkPolicyAmendment {
                                action: NetworkPolicyRuleAction::Deny,
                                ..
                            },
                    }
                    | ReviewDecision::Abort
                    | ReviewDecision::Denied { .. }
                    | ReviewDecision::TimedOut => (
                        RequestPermissionProfile::default(),
                        PermissionGrantScope::Turn,
                    ),
                };
                let response = RequestPermissionsResponse {
                    permissions,
                    scope,
                    strict_auto_review: false,
                };
                let response = Self::normalize_request_permissions_response(
                    requested_permissions,
                    response,
                    &context,
                );
                self.record_granted_request_permissions_for_turn(
                    &response,
                    &environment.selection.environment_id,
                    turn_context,
                );
                return Some(response);
            }
        }

        let _elicitation = self.services.elicitations.register();
        let registration = self
            .active_turn
            .lock()
            .await
            .as_ref()?
            .prompts
            .permissions
            .register(|tx_response| PendingRequestPermissions {
                tx_response,
                cancellation: cancellation_token.clone(),
                requested_permissions: requested_permissions.clone(),
                environment: environment.clone(),
                turn_context: Arc::clone(turn_context),
            });

        let event = EventMsg::RequestPermissions(RequestPermissionsEvent {
            reply_id: Some(registration.id),
            call_id,
            turn_id: turn_context.sub_id.clone(),
            environment_id: Some(environment.selection.environment_id.clone()),
            started_at_ms: now_unix_timestamp_ms(),
            reason: request.reason,
            permissions: requested_permissions,
            cwd: Some(cwd.clone().into()),
        });
        let _user_wait = self.start_user_wait_timing(turn_context, user_wait_owner.as_deref());
        self.send_event(turn_context, event).await;
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => None,
            response = registration.recv(self, |p| &p.permissions) => response,
        }
    }

    pub(crate) async fn request_user_input(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        args: RequestUserInputArgs,
    ) -> Option<RequestUserInputResponse> {
        self.prompt_user(turn_context, call_id, args, /*verify*/ false)
            .await
    }

    pub(crate) async fn prompt_user(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        args: RequestUserInputArgs,
        verify: bool,
    ) -> Option<RequestUserInputResponse> {
        let user_wait_owner = self.user_wait_timing_owner(turn_context, Some(&call_id));
        let elicitation = self.services.elicitations.register();
        let mut prompt = RequestUserInputEvent {
            reply_id: None,
            call_id,
            turn_id: turn_context.sub_id.clone(),
            questions: args.questions,
            is_blocking: args.is_blocking,
            auto_resolution_ms: args.auto_resolution_ms,
        };
        // Roots that preserve review evidence verify the answer before the tool resumes.
        let mut verify_on_return = verify.then(|| prompt.clone());
        let verify_on_accept = verify_on_return.take_if(|_| self.preserve_review_writes);
        let registration = self
            .active_turn
            .lock()
            .await
            .as_ref()?
            .prompts
            .questions
            .register(|tx_response| PendingUserInput {
                tx_response,
                verify_on_accept,
            });

        turn_context
            .turn_metadata_state
            .mark_user_input_requested_during_turn();
        let user_wait = self.start_user_wait_timing(turn_context, user_wait_owner.as_deref());
        prompt.reply_id = Some(registration.id);
        self.send_event(turn_context, EventMsg::RequestUserInput(prompt))
            .await;
        let mut accepted = registration.recv(self, |p| &p.questions).await?;
        drop(user_wait);
        drop(elicitation);
        if let Some(recording) = accepted.recording.take() {
            let _ = recording.await;
        } else if let Some(event) = accepted.verified_answer(verify_on_return) {
            self.record_retained_context(event).await;
        }
        Some(accepted.response)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "reserve answer order before releasing admission"
    )]
    pub(crate) async fn answer_question(&self, id: Uuid, response: RequestUserInputResponse) {
        let (pending, acceptance_order) = {
            let active = self.active_turn.lock().await;
            let Some(pending) = active
                .as_ref()
                .and_then(|turn| turn.prompts.questions.take(id))
            else {
                return;
            };
            (pending, self.reserve_user_input_order().await)
        };
        let mut accepted = AcceptedUserInputResponse {
            response,
            acceptance_order,
            recording: None,
        };
        // Publish the answer before waking the cancellable tool waiter.
        if let Some(event) = accepted.verified_answer(pending.verify_on_accept) {
            accepted.recording = self.start_retained_context(event).await;
        }
        let _ = pending.tx_response.send(accepted);
    }

    async fn answer_permissions(&self, id: Uuid, response: RequestPermissionsResponse) {
        let entry = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .and_then(|turn| turn.prompts.take_permissions(id));
        let Some(entry) = entry else { return };
        let sandbox_context = entry
            .environment
            .sandbox_context(/*additional_permissions*/ None);
        let response = Self::normalize_request_permissions_response(
            entry.requested_permissions,
            response,
            &sandbox_context.policy_context(),
        );
        self.record_granted_request_permissions_for_turn(
            &response,
            &entry.environment.selection.environment_id,
            &entry.turn_context,
        );
        let _ = entry.tx_response.send(response);
    }

    fn normalize_request_permissions_response(
        requested_permissions: RequestPermissionProfile,
        response: RequestPermissionsResponse,
        context: &FileSystemSandboxPolicyContext<'_>,
    ) -> RequestPermissionsResponse {
        if response.strict_auto_review && matches!(response.scope, PermissionGrantScope::Session) {
            return RequestPermissionsResponse {
                permissions: RequestPermissionProfile::default(),
                scope: PermissionGrantScope::Turn,
                strict_auto_review: false,
            };
        }

        if response.permissions.is_empty() {
            return response;
        }

        RequestPermissionsResponse {
            permissions: intersect_permission_profiles_with_context(
                requested_permissions.into(),
                response.permissions.into(),
                context,
            )
            .into(),
            scope: response.scope,
            strict_auto_review: response.strict_auto_review,
        }
    }

    fn record_granted_request_permissions_for_turn(
        &self,
        response: &RequestPermissionsResponse,
        environment_id: &str,
        turn_context: &TurnContext,
    ) {
        if response.permissions.is_empty() {
            return;
        }
        match response.scope {
            PermissionGrantScope::Turn => {
                let permissions: AdditionalPermissionProfile = response.permissions.clone().into();
                turn_context.record_granted_permissions(
                    environment_id,
                    permissions,
                    response.strict_auto_review,
                );
            }
            PermissionGrantScope::Session => {
                self.services.record_granted_permissions(
                    environment_id,
                    response.permissions.clone().into(),
                );
                self.mark_mcp_runtime_dirty(McpRefreshReason::SessionPermissionsGranted);
            }
        }
    }

    pub(crate) async fn active_turn_context_and_strict_auto_review(
        &self,
    ) -> Option<(
        Arc<TurnContext>,
        Arc<ResolvedStepSettings>,
        TurnEnvironmentSnapshot,
        bool,
    )> {
        let active = self.active_turn.lock().await;
        let active = active.as_ref()?;
        let running = active.running()?;
        let turn_context = Arc::clone(&running.turn_context);
        let settings = turn_context.next_step_settings();
        let strict_auto_review = turn_context.strict_auto_review_enabled();
        let environments = self.services.turn_environments.snapshot_now();
        Some((turn_context, settings, environments, strict_auto_review))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn notify_dynamic_tool_response(
        &self,
        call_id: &str,
        response: DynamicToolCallResult,
    ) {
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_dynamic_tool(call_id)
                }
                None => None,
            }
        };
        match entry {
            Some(tx_response) => {
                tx_response.send(response).ok();
            }
            None => {
                warn!("No pending dynamic tool call found for call_id: {call_id}");
            }
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    async fn take_pending_approval(
        &self,
        approval_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Option<(PendingApproval, Option<Arc<TurnContext>>)> {
        let active = self.active_turn.lock().await;
        let turn = active.as_ref()?;
        let pending = turn
            .take_pending_approval(approval_id, expected_turn_id)
            .await?;
        // A live Cancel interrupts the turn servicing the prompt, which can differ from its origin.
        let serving = turn
            .running()
            .map(|running| Arc::clone(&running.turn_context));
        Some((pending, serving))
    }

    pub async fn notify_approval(&self, approval_id: &str, decision: ReviewDecision) {
        if let Some((mut pending, _)) = self
            .take_pending_approval(approval_id, /*expected_turn_id*/ None)
            .await
        {
            let decision = pending.validate(decision);
            pending.resolve_command(&decision).await;
            pending.reply(decision);
        } else {
            warn!("No pending approval found for call_id: {approval_id}");
        }
    }

    pub(crate) fn response_item_create_time() -> serde_json::Number {
        let create_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        serde_json::Number::from_f64(create_time.as_secs_f64())
            .unwrap_or_else(|| serde_json::Number::from(create_time.as_secs()))
    }

    /// Adds the turn ID and creation time to newly created conversation items.
    pub(crate) fn stamp_response_item_for_history(item: &mut ResponseItem, turn_id: &str) {
        item.set_turn_id_if_missing(turn_id);
        item.set_create_time_if_missing(Self::response_item_create_time());
    }

    /// Prepares media for the model that received these items and keeps their existing IDs.
    /// Each saved original stays with the item that contains the prepared image.
    pub(crate) async fn prepare_conversation_items_for_history(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        items: Vec<ResponseItemEnvelope>,
    ) -> (Vec<ResponseItemEnvelope>, Vec<ImagePreparationMetadata>) {
        self.prepare_history_media(turn_context, model_info, items, HistorySource::Internal)
            .await
    }

    async fn prepare_history_media(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        mut items: Vec<ResponseItemEnvelope>,
        source: HistorySource<'_>,
    ) -> (Vec<ResponseItemEnvelope>, Vec<ImagePreparationMetadata>) {
        let thread_id = self.thread_id.to_string();
        let image_mode = ImagePreparationMode::for_model(&turn_context.config.features, model_info);
        let resize_notices = if turn_context
            .config
            .features
            .enabled(Feature::ImageResizeNotice)
        {
            ImageResizeNoticeMode::Enabled
        } else {
            ImageResizeNoticeMode::Disabled
        };
        // Keep nested image-upload futures out of every caller's future frame.
        let image_preparations = Box::pin(prepare_image_response_items(
            &thread_id,
            turn_context.config.ephemeral,
            &mut items,
            image_mode,
            resize_notices,
            self.services.image_store.as_ref(),
        ))
        .await;
        let budget =
            with_serialization_allowance(model_info.truncation_policy.into()).token_budget();
        for envelope in &mut items {
            if matches!(
                envelope.item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
            ) && envelope.item.audio_parts().next().is_some()
            {
                let cancellation = match source {
                    HistorySource::Tool(token) => token.clone(),
                    _ => turn_context.input_audio_cancellation(),
                };
                self.prepare_tool_audio(turn_context, envelope, &cancellation, &thread_id, budget)
                    .await;
            } else if !matches!(source, HistorySource::Client) || !envelope.item.is_user_message() {
                prepare_audio_response_items(std::slice::from_mut(&mut envelope.item));
            }
            let item = &mut envelope.item;
            // Most response items get their passthrough turn ID at the durable history boundary.
            Self::stamp_response_item_for_history(item, &turn_context.sub_id);
            self.assign_missing_response_item_id(item);
        }
        (items, image_preparations)
    }

    pub(crate) fn assign_missing_response_item_id(&self, item: &mut ResponseItem) {
        assign_missing_item_id(item, &self.context_ids);
    }

    pub(crate) fn response_item_from_user_input(
        &self,
        input: &[ResolvedUserInput],
    ) -> ResponseItem {
        Self::response_item_from_user_input_with_image_positions(input).0
    }

    fn response_item_from_user_input_with_image_positions(
        input: &[ResolvedUserInput],
    ) -> (ResponseItem, HashMap<usize, usize>) {
        let (message, mapping) =
            ResolvedUserInput::into_message(input, LocalImagePreparation::Defer);
        let mut item = ResponseItem::from(message);
        if let ResponseItem::Message {
            internal_chat_message_metadata_passthrough,
            ..
        } = &mut item
        {
            *internal_chat_message_metadata_passthrough =
                Some(InternalChatMessageMetadataPassthrough {
                    content_item_kinds: Some(mapping.kinds),
                    content_item_metadata: Some(mapping.sources),
                    ..Default::default()
                });
        }
        (item, mapping.image_positions)
    }

    /// Appends to history, persists the prepared items, then notifies raw-item observers.
    /// Execution callers supply their captured model; standalone callers need no tool runtime.
    pub(crate) async fn record_conversation_items(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        items: &[ResponseItem],
    ) {
        self.record_annotated_conversation_items(
            turn_context,
            model_info,
            items
                .iter()
                .cloned()
                .map(ResponseItemEnvelope::new)
                .collect(),
        )
        .await;
    }

    async fn record_prepared_conversation_items(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        items: Vec<ResponseItemEnvelope>,
        image_preparations: Vec<ImagePreparationMetadata>,
    ) -> u64 {
        // Ordinary history persistence retains its existing best-effort behavior.
        self.record_prepared_items(
            turn_context,
            model_info,
            items,
            image_preparations,
            /*durable*/ None,
            /*origin*/ None,
        )
        .await
        .unwrap_or_default()
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "a durable realtime admission must publish history atomically with respect to other history writers"
    )]
    async fn record_prepared_items(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        mut items: Vec<ResponseItemEnvelope>,
        image_preparations: Vec<ImagePreparationMetadata>,
        durable: Option<DurableRecord<'_>>,
        origin: Option<InputOrigin>,
    ) -> std::io::Result<u64> {
        // Save the originating history budget for replay.
        // Preserve any existing tool-specific override.
        let policy: codex_utils_output_truncation::TruncationPolicy =
            model_info.truncation_policy.into();
        for envelope in &mut items {
            if matches!(
                envelope.item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
            ) {
                envelope
                    .metadata
                    .get_or_insert_default()
                    .history_truncation_token_limit
                    .get_or_insert_with(|| with_serialization_allowance(policy).token_budget());
            }
        }
        let has_user_turn_boundary = items
            .iter()
            .any(|envelope| crate::context_manager::is_user_turn_boundary(&envelope.item));
        // Prepare settings before publishing review evidence so there is no await
        // between recording the revision and handing the append to the session.
        let prepare_before_recording = durable.is_some() || self.preserve_review_writes;
        let mut early_guard = if prepare_before_recording
            && has_user_turn_boundary
            && self.reference_context_item().await.is_none()
        {
            Some(thread_settings::acquire_owned_persistence_lock(self).await)
        } else {
            None
        };
        let initial_settings_pending = early_guard.is_some()
            && self.reference_context_item().await.is_none()
            && self.state.lock().await.initial_settings_pending();
        let mut early_settings = if initial_settings_pending {
            Some(thread_settings::applied_event(self).await)
        } else {
            None
        };
        let mut response_items = items
            .iter()
            .map(|envelope| envelope.item.clone())
            .collect::<Vec<_>>();
        let mut review_write = None;
        let mut pending_handoff = None;
        {
            let mut state = self.state.lock().await;
            let pending_orders = turn_context
                .extension_data
                .get::<retained_context::PendingAssistantMessageOrders>();
            for envelope in &mut items {
                if envelope
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.compaction_output)
                {
                    continue;
                }
                if matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "assistant")
                    || matches!(&envelope.item, ResponseItem::FunctionCall { .. })
                    || crate::context::is_user_authorization_message(&envelope.item)
                {
                    let message_order = pending_orders.as_ref().and_then(|orders| {
                        orders
                            .0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(envelope.item.id()?.as_str())
                    });
                    // Preserve input acceptance and source-message start order.
                    // Synthetic messages still receive their order here.
                    envelope
                        .metadata
                        .get_or_insert_default()
                        .user_input_order
                        .get_or_insert_with(|| {
                            message_order.unwrap_or_else(|| state.history.reserve_input_order())
                        });
                }
            }
            if let Some(DurableRecord::RealtimeHandoff(prepared)) = durable {
                let envelope = if let Some(cached) = &prepared.cached_envelope {
                    cached.clone()
                } else {
                    let [envelope] = items.as_slice() else {
                        return Err(std::io::Error::other(
                            "realtime admission must contain one input",
                        ));
                    };
                    envelope.clone()
                };
                let (envelope, guard) = self
                    .record_realtime_handoff_input(
                        &mut state,
                        &turn_context.sub_id,
                        envelope,
                        prepared,
                        early_settings.take(),
                        policy,
                    )
                    .await?;
                pending_handoff = Some((prepared, guard));
                response_items = vec![envelope.item.clone()];
                items = vec![envelope];
            } else if matches!(&durable, Some(DurableRecord::RealtimeChunk)) {
                let [envelope] = items.as_slice() else {
                    return Err(std::io::Error::other(
                        "realtime chunk must contain one input",
                    ));
                };
                let envelope = self
                    .record_realtime_chunk_input(
                        &mut state,
                        envelope.clone(),
                        early_settings.take(),
                        policy,
                    )
                    .await?;
                response_items = vec![envelope.item];
            } else {
                state
                    .pending_audio_duration_ids
                    .extend(file_audio::file_ids(&items).cloned());
                let ((), token) = self.record_review_evidence(&mut state.history, |history| {
                    history.record_annotated_items(&mut items, policy);
                });
                // Injected mail bypasses native delivery, so it has no source response ID.
                let hosted = turn_context.config.multi_agent_v2.disable_native_tools;
                if (hosted || turn_context.multi_agent_version.uses_v2_runtime())
                    && !self.services.executed_tool_calls.captures_result_bodies()
                {
                    let recipient =
                        (!hosted).then_some(turn_context.turn_metadata_state.agent_name.as_str());
                    state.pending_reports.record_unknown(&items, recipient);
                }
                review_write = token;
            }
            if let Some(origin) = origin {
                origin.record(turn_context);
            }
            if initial_settings_pending {
                state.take_initial_settings_pending();
            }
            state
                .current_time_reminder
                .note_recorded_items(&response_items);
        }
        let recorded_through = items
            .iter()
            .filter_map(|item| item.metadata.as_ref()?.history_sequence)
            .max()
            .unwrap_or_default();
        for image in image_preparations {
            self.services
                .analytics_events_client
                .track_image_preparation(ImagePreparationFact {
                    turn_id: turn_context.sub_id.clone(),
                    metadata: image,
                });
        }
        if let Some((prepared, guard)) = pending_handoff {
            self.finish_realtime_handoff(prepared, &items[0], guard)
                .await;
        } else if !matches!(&durable, Some(DurableRecord::RealtimeChunk)) {
            let settings_guard = if !prepare_before_recording
                && has_user_turn_boundary
                && self.reference_context_item().await.is_none()
            {
                Some(thread_settings::acquire_persistence_lock(self).await)
            } else {
                None
            };
            let initial_settings = if settings_guard.is_some()
                && self.reference_context_item().await.is_none()
                && self.state.lock().await.take_initial_settings_pending()
            {
                Some(thread_settings::applied_event(self).await)
            } else {
                early_settings
            };
            let rollout_items = initial_settings
                .into_iter()
                .map(RolloutItem::EventMsg)
                .chain(items.into_iter().map(RolloutItem::ResponseItem))
                .collect::<Vec<_>>();
            if let Some(write) = review_write {
                if let Some(recording) =
                    self.start_review_write(rollout_items, write, early_guard.take())
                {
                    let _ = recording.await;
                }
            } else {
                self.persist_rollout_items(&rollout_items).await;
            }
            drop(settings_guard);
        }
        drop(early_guard);
        if turn_context.config.memories.disable_on_external_context
            && let Some(item) = response_items
                .iter()
                .find(|item| matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. }))
        {
            mark_thread_memory_mode_polluted_if_external_context(self, turn_context, item).await;
        }
        self.send_raw_response_items(&turn_context.sub_id, &response_items)
            .await;
        Ok(recorded_through)
    }

    pub(crate) async fn record_step_world_state_if_changed(
        &self,
        step_context: &step_context::StepContext,
    ) -> CodexResult<Arc<WorldState>> {
        let turn_context = step_context.turn.as_ref();
        // Render model-visible state from the same step used to build and run tools.
        let world_state = self
            .build_world_state_for_step(step_context, /*new_window*/ false)
            .await?;
        let (world_state_snapshot, mut fragments, world_state_item) = self
            .state
            .lock()
            .await
            .history
            .render_step_world_state(&world_state);
        world_state.resolve_host_roster(&mut fragments).await;
        let items = crate::context_manager::updates::merge_world_state_updates(fragments);
        if !items.is_empty() {
            self.record_conversation_items(turn_context, &step_context.settings.model_info, &items)
                .await;
        }

        self.commit_world_state(world_state_snapshot, world_state_item)
            .await;
        Ok(Self::share_step_context(step_context, world_state))
    }

    async fn commit_world_state(
        &self,
        world_state_snapshot: WorldStateSnapshot,
        world_state_item: Option<WorldStateItem>,
    ) {
        self.state
            .lock()
            .await
            .history
            .set_world_state_baseline(world_state_snapshot);
        // Record the patch after the context it describes is present in model history.
        if let Some(world_state_item) = world_state_item {
            self.persist_rollout_items(&[RolloutItem::WorldState(world_state_item)])
                .await;
        }
    }

    /// Retains a selected candidate for the matching active turn, if any.
    pub(crate) async fn set_last_known_step_context(&self, step_context: &Arc<StepContext>) {
        self.retain_step_context(step_context, /*immediate*/ None)
            .await;
    }

    async fn retain_step_context(
        &self,
        step_context: &Arc<StepContext>,
        immediate: Option<(Uuid, &StepPreparationTiming)>,
    ) {
        let selected = Instant::now();
        let turn_state = self.turn_state_for(&step_context.turn).await;
        let retained = turn_state.is_some();
        if let Some(turn_state) = turn_state {
            turn_state.lock().await.last_known_step_context = Some(Arc::clone(step_context));
        }
        let finished = Instant::now();
        let (preparation_id, deferred_us, offsets) = if let Some((id, timing)) = immediate {
            (id, None, timing.offsets(finished))
        } else if let Some(slot) = step_context.extension_data.remove::<PendingPreparation>()
            && let Some(pending) = slot.get()
        {
            let (delay, offsets) = pending.summary(selected, finished);
            (pending.id, Some(delay), offsets)
        } else {
            return;
        };
        let [instructions_us, tools_us, joined_us, resumed_us] = offsets;
        info!(
            thread_id = %self.thread_id,
            turn_id = %step_context.turn.sub_id,
            %preparation_id,
            retained,
            instructions_us,
            tools_us,
            joined_us,
            resumed_us,
            deferred_us,
            "step_preparation_us"
        );
    }

    /// Captures one request-scoped view of dynamic state and retains it for the active turn.
    ///
    /// This may refresh filesystem-derived state. Normal turns should call it only from
    /// `run_turn` and pass the result down; standalone request or history boundaries may capture
    /// their own step. Use speculative capture for a step that may not execute.
    pub(crate) async fn capture_step_context(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        cancellation_token: &CancellationToken,
    ) -> CodexResult<Arc<StepContext>> {
        self.capture_step_context_with_required_mcp_servers(
            turn_context,
            cancellation_token,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
    }

    /// Captures and retains a step with the required MCP startup dependencies.
    pub(crate) async fn capture_step_context_with_required_mcp_servers(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        cancellation_token: &CancellationToken,
        required_servers: &[String],
        required_plugins: &HashSet<String>,
    ) -> CodexResult<Arc<StepContext>> {
        let preparation_id = PreparationId::reserve(&turn_context);
        let (step_context, timing) = self
            .capture_step_context_inner(
                turn_context,
                cancellation_token,
                required_servers,
                required_plugins,
                preparation_id,
            )
            .await?;
        self.retain_step_context(&step_context, preparation_id.map(|id| (id, &timing)))
            .await;
        Ok(step_context)
    }

    /// Prepares a candidate step without replacing the active turn's retained context.
    /// The caller must retain it explicitly if it is selected for execution.
    pub(crate) async fn capture_speculative_step_context(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        cancellation_token: &CancellationToken,
    ) -> CodexResult<Arc<StepContext>> {
        self.capture_speculative_step_context_with_required_mcp_servers(
            turn_context,
            cancellation_token,
            /*required_servers*/ &[],
            /*required_plugins*/ &HashSet::new(),
        )
        .await
    }

    async fn capture_speculative_step_context_with_required_mcp_servers(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        cancellation_token: &CancellationToken,
        required_servers: &[String],
        required_plugins: &HashSet<String>,
    ) -> CodexResult<Arc<StepContext>> {
        let preparation_id = PreparationId::reserve(&turn_context);
        let (step, timing) = self
            .capture_step_context_inner(
                turn_context,
                cancellation_token,
                required_servers,
                required_plugins,
                preparation_id,
            )
            .await?;
        if let Some(id) = preparation_id {
            // A window reset can use the candidate without retaining it for a model request.
            let slot = step.extension_data.get_or_init(PendingPreparation::new);
            let [instructions_us, tools_us, joined_us, prepared_us] =
                timing.offsets(Instant::now());
            info!(
                thread_id = %self.thread_id,
                turn_id = %step.turn.sub_id,
                preparation_id = %id,
                instructions_us,
                tools_us,
                joined_us,
                prepared_us,
                "candidate_preparation_us"
            );
            slot.get_or_init(|| DeferredPreparation {
                id,
                timing,
                // A synchronous log write is still preparation, not selection delay.
                available: Instant::now(),
            });
        }
        Ok(step)
    }

    fn inherits_root_service_tier(&self, turn_context: &TurnContext) -> bool {
        if turn_context
            .initial_settings
            .spawn_service_tier_override()
            .is_some()
        {
            return false;
        }
        match &self.agent_runtime {
            crate::agent::host::AgentRuntimeServices::Controller => matches!(
                turn_context.session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
            ),
            crate::agent::host::AgentRuntimeServices::Host(_) => {
                crate::agent::host::host_child_uses_shared_service_tier(self)
            }
        }
    }

    #[tracing::instrument(
        name = "step_context.capture",
        level = "info",
        skip_all,
        fields(
            thread_id = %self.thread_id,
            turn_id = %turn_context.sub_id,
            preparation_id = preparation_id.map(tracing::field::display)
        )
    )]
    async fn capture_step_context_inner(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        cancellation_token: &CancellationToken,
        required_servers: &[String],
        required_plugins: &HashSet<String>,
        preparation_id: Option<Uuid>,
    ) -> CodexResult<(Arc<StepContext>, StepPreparationTiming)> {
        // Read the step's model and record its environments together so an update cannot split them.
        // Match apply_turn_settings and activate_turn_environments: active_turn before state.
        // Wait for executor startup below, after releasing both locks.
        let (mut settings, active_collaboration_mode, environments, inherited_environments) = {
            let (_active, state) = self
                .lock_active_with(&self.state)
                .or_cancel(cancellation_token)
                .await?;
            let settings = turn_context.next_step_settings();
            let active_collaboration_mode =
                settings.active_collaboration_mode(state.history.reference_context_item_ref());
            (
                settings,
                active_collaboration_mode,
                self.services.turn_environments.snapshot(),
                self.features
                    .enabled(Feature::SubagentThreadEnvironments)
                    .then(|| self.services.turn_environments.configured_snapshot_now()),
            )
        };
        if self.inherits_root_service_tier(&turn_context) {
            let root_service_tier = tokio::select! {
                biased;
                tier = crate::agent::host::service_tier(self, settings.selected().service_tier.clone()) => tier,
                _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            };
            if settings.selected().service_tier != root_service_tier {
                let mut selected = settings.selected().clone();
                selected.service_tier = root_service_tier;
                let mut inherited_settings = ResolvedStepSettings::new(
                    Arc::new(selected),
                    Arc::clone(&settings.model_info),
                    &self.features,
                );
                inherited_settings.mcp_approvals_reviewer_override =
                    settings.mcp_approvals_reviewer_override;
                settings = Arc::new(inherited_settings);
            }
        }
        if self.isolation == codex_extension_api::SessionIsolation::Explicit {
            // Drop catalog prompts on the captured step without changing shared model or approval policy.
            let step = Arc::make_mut(&mut settings);
            let model = Arc::make_mut(&mut step.model_info);
            model.model_messages = Some(ModelMessages {
                instructions_template: turn_context
                    .config
                    .base_instructions
                    .as_deref()
                    .map(Into::into),
                persistent_instructions: Some("".into()),
                ..Default::default()
            });
        }
        let dynamic_tools = self.dynamic_tools().await;
        let token_budget = token_budget::resolve_token_budget(
            turn_context.configured_token_budget.as_ref(),
            turn_context.use_model_token_budget_defaults,
            settings.model_info.as_ref(),
        );
        let session_telemetry = settings.telemetry(&turn_context.session_telemetry);
        // Use one policy for the prompt, tool descriptions and calls made by this step.
        let mut environments = environments.or_cancel(cancellation_token).await?;
        environments.status_mode = if turn_context
            .config
            .features
            .enabled(Feature::TruthfulEnvironmentStatus)
        {
            EnvironmentStatusMode::OnUse
        } else {
            EnvironmentStatusMode::Inline
        };
        let mapping = &self.services.model_id_mapping;
        let parent_names = environments
            .environment_names(mapping)
            .or_cancel(cancellation_token)
            .await??;
        let child_only = if parent_names.is_assigned()
            && let Some(child) = &inherited_environments
        {
            let mut pairs = child
                .environment_ids(mapping)
                .or_cancel(cancellation_token)
                .await??;
            pairs.retain(|pair| !parent_names.can_name(pair.registered().as_str()));
            pairs
        } else {
            Vec::new()
        };
        // Keep both preparation futures off caller stacks while they are live together.
        let started = Instant::now();
        let load_agents_md = Box::pin(async {
            let (loaded_agents_md, warnings) = self
                .services
                .agents_md_manager
                .refresh(&turn_context.config, &environments)
                .or_cancel(cancellation_token)
                .await?;
            self.emit_instruction_warnings(warnings).await;
            loaded_agents_md.map(|docs| (docs, Instant::now()))
        });
        let prepare_tools = Box::pin(async {
            let selected_capability_roots = self
                .resolve_selected_capability_roots_for_step(&environments)
                .await;
            let ready_selected_capability_roots =
                Self::ready_selected_capability_roots(&selected_capability_roots);
            let (executor_capability_discovery_v2, inventory_changed) = self
                .executor_capability_discovery_for_step_v2(
                    &turn_context.config,
                    &environments,
                    /*skill_turn*/ None,
                )
                .await;
            let v2_snapshots = executor_capability_discovery_v2.as_ref();
            let (executor_capability_discovery, discovery_recovered) = if v2_snapshots.is_some() {
                (None, false)
            } else {
                self.executor_capability_discovery_for_step(
                    &turn_context.config,
                    &selected_capability_roots,
                    &environments,
                    executor_capability_discovery_v2.as_deref(),
                    /*skill_turn*/ None,
                )
                .await
            };
            if inventory_changed {
                self.mark_mcp_runtime_dirty(McpRefreshReason::ExecutorCapabilityInventoryChanged);
            }
            if discovery_recovered {
                self.mark_mcp_runtime_dirty(McpRefreshReason::ExecutorCapabilityDiscoveryRecovered);
            }
            let extension_data =
                codex_extension_api::ExtensionData::new(turn_context.sub_id.clone());
            if turn_context.config.include_environment_context
                && let Some(local) = environments.local()
            {
                extension_data.insert(codex_extension_api::LocalEnvironmentName(
                    local.selection.environment_id.clone(),
                ));
            }
            extension_data.insert(extension_metrics::from_session_telemetry(
                session_telemetry.clone(),
            ));
            extension_data.insert_arc(Arc::clone(&settings.model_info.model));
            extension_data.insert_arc(Arc::clone(&turn_context.config));
            extension_data.insert(Arc::clone(&dynamic_tools));
            // Standalone and hosted search must use the same turn-scoped permission mode.
            extension_data.insert(turn_context.config.web_search_mode.value());
            if let Some(catalog) = turn_context
                .extension_data
                .get::<codex_utils_plugins::PluginIndex>()
            {
                extension_data.insert_arc(catalog);
            }
            if turn_context.config.use_search_mcp == Some(true) {
                extension_data.insert(codex_api::SearchMcpSettings {
                    allowed_domains: turn_context
                        .config
                        .web_search_config
                        .as_ref()
                        .and_then(|search| search.filters.as_ref())
                        .and_then(|filters| filters.allowed_domains.clone()),
                    ephemeral: turn_context.config.ephemeral,
                });
            }
            extension_data.insert_arc(
                self.host_skills_for_step(&turn_context, &environments)
                    .await,
            );
            if crate::skills::pathless_host_skills_enabled(&turn_context, &settings.model_info)
                || turn_context
                    .config
                    .features
                    .enabled(Feature::HostSkillsRead)
            {
                extension_data.insert(self.host_skill_reads(&turn_context, &environments));
            }
            if settings.model_info.compress_skill_paths.unwrap_or_else(|| {
                turn_context
                    .config
                    .features
                    .enabled(Feature::CompressSkillPaths)
            }) {
                extension_data.insert(codex_skills_extension::CompressSkillPaths);
            }
            // Only skill discovery may use a turn's temporary file access. Plugin servers and
            // hooks use the session inventory because they can outlive the step.
            let turn_skill_discovery =
                if let Some(grants) = turn_context.turn_skill_filesystem_grants(&environments) {
                    if turn_context
                        .config
                        .features
                        .enabled(Feature::SkillCatalogDeltas)
                        || turn_context
                            .config
                            .uses_grouped_skill_catalog(&settings.model_info)
                    {
                        extension_data.insert(grants);
                    }
                    let (v2, _) = self
                        .executor_capability_discovery_for_step_v2(
                            &turn_context.config,
                            &environments,
                            Some(&turn_context),
                        )
                        .await;
                    let (v1, _) = self
                        .executor_capability_discovery_for_step(
                            &turn_context.config,
                            &selected_capability_roots,
                            &environments,
                            v2.as_deref(),
                            Some(&turn_context),
                        )
                        .await;
                    Some((v1, v2))
                } else {
                    None
                };
            if let Some(messages) = settings
                .model_info
                .model_messages
                .as_ref()
                .and_then(|messages| messages.tools.as_ref())
                .and_then(|tools| tools.multi_agent.as_ref())
            {
                extension_data.insert(messages.clone());
            }
            let model_messages = ResolvedModelMessages::from_model(&settings.model_info);
            if let Some(messages) = model_messages.history() {
                extension_data.insert(messages.clone());
            }
            if let Some(messages) = model_messages.notes() {
                extension_data.insert(messages.clone());
            }
            let captured_executor_discovery_v2 = executor_capability_discovery_v2.as_deref();
            // Let Apps list skills and plugins during warmup without serializing
            // the parallel read of project instructions behind the first tool list.
            if turn_context.sub_id == INITIAL_SUBMIT_ID {
                self.services
                    .mcp_runtime
                    .wait_for_initial_apps_inventory()
                    .await;
            }
            let catalogs = self.lock_cloud_catalogs().await;
            let (mcp, prepared_recommendations) = tokio::join!(
                // MCP refresh can be large; keep it off the sampling request's stack.
                Box::pin(self.mcp_runtime_for_step(
                    turn_context.as_ref(),
                    &settings.model_info.slug,
                    &selected_capability_roots,
                    captured_executor_discovery_v2,
                    required_servers,
                    required_plugins,
                )),
                async {
                    if self.isolation != codex_extension_api::SessionIsolation::Explicit
                        && tool_suggest_enabled(&turn_context)
                    {
                        Some(PreparedToolRecommendations::load(self, &turn_context).await)
                    } else {
                        None
                    }
                },
            );
            let mcp = mcp?;
            // Skill and hook admission must use the policy published with this binding.
            let mut plugin_config = turn_context.config.as_ref().clone();
            plugin_config.plugins = mcp.config().plugins.clone();
            plugin_config.config_layer_stack = mcp.config().config_layer_stack.clone();
            let file_systems = crate::mcp::selected_root_file_systems(&selected_capability_roots);
            let selected_environments = environments.all_selections();
            let select_plugins = |discovery, discovery_v2| {
                self.services.mcp_manager.selected_plugins_for_step(
                    codex_extension_api::McpServerContributionContext::for_step(
                        &plugin_config,
                        &self.services.mcp_thread_init,
                        &self.services.thread_extension_data,
                        &turn_context.originator,
                        &ready_selected_capability_roots,
                        discovery,
                        discovery_v2,
                    )
                    .with_selected_root_file_systems(&file_systems)
                    .with_session_source(&turn_context.session_source)
                    .with_selected_environments(&selected_environments),
                    &mcp.config().plugins,
                    &turn_context.disabled_plugin_ids,
                )
            };
            // Resolve skill ownership from the same inventory as skill discovery.
            let (skill_discovery, skill_discovery_v2) = match &turn_skill_discovery {
                Some((v1, v2)) => (v1.as_deref(), v2.as_deref()),
                None => (
                    executor_capability_discovery.as_deref(),
                    executor_capability_discovery_v2.as_deref(),
                ),
            };
            let selected_plugins = select_plugins(skill_discovery, skill_discovery_v2).await;
            // V2 hooks match accepted installations from the session inventory. V1 hooks
            // only need the explicit disabled IDs, already present in selected_plugins.
            let session_plugins =
                if turn_skill_discovery.is_some() && executor_capability_discovery_v2.is_some() {
                    Some(
                        select_plugins(
                            executor_capability_discovery.as_deref(),
                            executor_capability_discovery_v2.as_deref(),
                        )
                        .await,
                    )
                } else {
                    None
                };
            extension_data.insert(selected_capability_roots);
            let executor_hook_sources = crate::hook_runtime::prepare_executor_hook_sources(
                &mcp,
                session_plugins.as_ref().unwrap_or(&selected_plugins),
                executor_capability_discovery.as_deref(),
                executor_capability_discovery_v2.as_deref(),
            );
            let mut filesystem_access = HashMap::new();
            for environment in environments.turn_environments() {
                let environment_id = &environment.selection.environment_id;
                let grants = turn_context.granted_permissions(environment_id);
                filesystem_access.insert(environment_id, environment.fs_accessor(grants));
            }
            let accessed_roots = ready_selected_capability_roots
                .iter()
                .filter_map(|root| {
                    let codex_protocol::capabilities::CapabilityRootLocation::Environment {
                        environment_id,
                        ..
                    } = &root.location;
                    Some(codex_extension_api::AccessedSelectedCapabilityRoot {
                        root,
                        fs: filesystem_access.get(environment_id)?,
                    })
                })
                .collect::<Vec<_>>();
            for contributor in self.services.extensions.tool_contributors() {
                prepare_tool_contributor_for_step(
                    contributor.as_ref(),
                    codex_extension_api::StepPreparationInput {
                        turn_id: &turn_context.sub_id,
                        ready_selected_capability_roots: &accessed_roots,
                        executor_capability_discovery: skill_discovery,
                        executor_capability_discovery_v2: skill_discovery_v2,
                        selected_plugins: &selected_plugins,
                        session_store: &self.services.session_extension_data,
                        thread_store: &self.services.thread_extension_data,
                        turn_store: turn_context.extension_data.as_ref(),
                        step_store: &extension_data,
                    },
                    cancellation_token,
                )
                .await?;
            }
            drop(catalogs);
            extension_data.insert(selected_plugins);
            let tool_router = turn::built_tools(
                self.as_ref(),
                turn_context.as_ref(),
                &settings.model_info,
                &environments,
                &mcp,
                &extension_data,
                prepared_recommendations,
                &dynamic_tools,
            )
            .await?;
            Ok::<_, CodexErr>((
                executor_hook_sources,
                mcp,
                tool_router,
                extension_data,
                Instant::now(),
            ))
        });
        // Tool discovery can stall behind the same instruction read. Only instruction errors
        // can short-circuit so tool failures and cancellation still allow warnings to be delivered.
        let ((loaded_agents_md, instructions), prepared_tools) = tokio::try_join!(
            load_agents_md,
            prepare_tools.or_cancel(cancellation_token).map(Ok),
        )?;
        let joined = Instant::now();
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        let (executor_hook_sources, mcp, tool_router, extension_data, tools) = prepared_tools??;
        // Tool preparation sees only the parent. A spawn can also name child-only bindings.
        let environment_names = match parent_names {
            EnvironmentNames::Assigned(parent) if !child_only.is_empty() => {
                EnvironmentNames::Assigned(parent.iter().cloned().chain(child_only).collect())
            }
            names => names,
        };
        let inherited_environments = inherited_environments.unwrap_or_else(|| environments.clone());
        let step = Arc::new(StepContext {
            active_collaboration_mode,
            sampled_through_sequence: None,
            native_realtime_origin: Default::default(),
            worker_self_stop: None,
            source_response_id: Default::default(),
            serving_assessment: None,
            guardian_probe: None,
            hook_rewrote_input: false,
            turn_cancellation: cancellation_token.clone(),
            preempt: turn_context
                .config
                .features
                .enabled(Feature::InstantInterrupt)
                .then(CancellationToken::new),
            realtime: self.conversation.snapshot().await,
            settings,
            token_budget,
            session_telemetry,
            turn: turn_context,
            extension_data: Arc::new(extension_data),
            environments,
            environment_names,
            inherited_environments,
            executor_hook_sources,
            mcp,
            tool_router,
            loaded_agents_md,
            renderer: None,
        });
        if let Some(id) = preparation_id {
            step.extension_data.insert(PreparationId(id));
        }
        let timing = StepPreparationTiming {
            started,
            instructions,
            tools,
            joined,
        };
        Ok((step, timing))
    }

    /// Builds the same history item whether the recipient is live or has been evicted.
    pub(crate) fn inter_agent_history_item(
        communication: &crate::PendingAgentMessage,
        config: &Config,
    ) -> ResponseItem {
        Self::annotate_agent_message(communication.to_model_input_item(), config)
    }

    pub(crate) fn annotate_agent_message(
        mut response_item: ResponseItem,
        config: &Config,
    ) -> ResponseItem {
        if let ResponseItem::AgentMessage {
            content,
            internal_chat_message_metadata_passthrough,
            ..
        } = &mut response_item
        {
            internal_chat_message_metadata_passthrough
                .get_or_insert_default()
                .content_item_metadata
                .get_or_insert_with(|| {
                    vec![
                        ContentItemMetadata::tool(Some(
                            config
                                .multi_agent_v2
                                .tool_namespace
                                .clone()
                                .map(ContentItemNamespace::from)
                                .unwrap_or(ContentItemNamespace::Functions),
                        ));
                        content.len()
                    ]
                });
        }
        response_item
    }

    pub(crate) async fn record_inter_agent_communication(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        communication: impl Into<crate::PendingAgentMessage>,
    ) {
        let communication = communication.into();
        let response_item = Self::inter_agent_history_item(&communication, &turn_context.config);
        let (mut prepared, _) = self
            .prepare_conversation_items_for_history(
                turn_context,
                model_info,
                vec![ResponseItemEnvelope::new(response_item)],
            )
            .await;
        let mut response_item = prepared.remove(0);
        let items = [response_item.item.clone()];
        // A send confirmed after the pending snapshot must not reach the rollout
        // before this boundary; older readers assign deliveries by physical order.
        let boundary = self
            .code_mode_message_tasks
            .communication_boundary
            .acquire()
            .await
            .unwrap_or_else(|_| unreachable!("communication boundary remains open"));
        // Older readers assign delivered assistant messages to the next physical
        // communication boundary, so persist earlier confirmed sends first.
        let (order, pending) = {
            let mut state = self.state.lock().await;
            (
                state.history.reserve_input_order(),
                self.pending_code_mode_message_recordings(),
            )
        };
        response_item
            .metadata
            .get_or_insert_default()
            .user_input_order = Some(order);
        for mut recording in pending {
            let _ = recording.changed().await;
        }
        let mut delivery = communication.delivery.as_ref();
        let mut result_write = None;
        {
            let mut state = self.state.lock().await;
            state.current_time_reminder.note_recorded_items(&items);
            state.history.record_annotated_items(
                std::slice::from_mut(&mut response_item),
                model_info.truncation_policy.into(),
            );
            if !self.services.executed_tool_calls.captures_result_bodies()
                && let Some(source) = &communication.predecessor
            {
                let sequence = state.history.input_sequence();
                Arc::make_mut(&mut state.pending_reports).record(sequence, source.0.as_deref());
            }
            // Both queued and batched agent mail can add instructions to a voice turn.
            InputOrigin::UNKNOWN.record(turn_context);
            // Record the item and its sender at the history write, before shutdown can cancel persistence.
            self.services
                .rollout_thread_trace
                .record_history_item_accepted(
                    &turn_context.sub_id,
                    &response_item.item,
                    communication
                        .delivery
                        .as_ref()
                        .and_then(|d| d.source_tool_call_id.as_ref()),
                );
        }
        if let Some(delivery) = delivery.take() {
            result_write = delivery.consumed(self.thread_id);
        }
        let saved = self
            .persist_rollout_items(&[
                RolloutItem::InterAgentCommunicationMetadata {
                    trigger_turn: communication.trigger_turn,
                },
                RolloutItem::ResponseItem(response_item),
            ])
            .await;
        if saved
            && self.live_thread().is_some()
            && let Some(write) = result_write
        {
            write.confirm();
        }
        drop(boundary);
        let [item] = items;
        self.send_event(
            turn_context,
            EventMsg::RawResponseItem(RawResponseItemEvent { item }),
        )
        .await;
    }

    async fn maybe_warn_on_server_model_mismatch(
        self: &Arc<Self>,
        step_context: &StepContext,
        server_model: String,
    ) -> bool {
        let turn_context = &step_context.turn;
        let requested_model = step_context.settings.model_info.slug.clone();
        let server_model_normalized = server_model.to_ascii_lowercase();
        let requested_model_normalized = requested_model.to_ascii_lowercase();
        if server_model_normalized == requested_model_normalized {
            info!("server reported model {server_model} (matches requested model)");
            return false;
        }

        warn!("server reported model {server_model} while requested model was {requested_model}");

        let warning_message = format!(
            "Your account was flagged for potentially high-risk cyber activity and this request was routed to gpt-5.2 as a fallback. To regain access to gpt-5.3-codex, apply for trusted access: {CYBER_VERIFY_URL} or learn more: {CYBER_SAFETY_URL}"
        );

        self.send_event(
            turn_context,
            EventMsg::ModelReroute(ModelRerouteEvent {
                from_model: requested_model.clone(),
                to_model: server_model.clone(),
                reason: ModelRerouteReason::HighRiskCyberActivity,
            }),
        )
        .await;

        self.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: warning_message.clone(),
            }),
        )
        .await;
        true
    }

    pub(crate) async fn emit_model_verification(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        verifications: Vec<ModelVerification>,
    ) {
        self.send_event(
            turn_context,
            EventMsg::ModelVerification(ModelVerificationEvent { verifications }),
        )
        .await;
    }

    pub(crate) async fn emit_turn_moderation_metadata(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        metadata: TurnModerationMetadataEvent,
    ) {
        self.send_event(turn_context, EventMsg::TurnModerationMetadata(metadata))
            .await;
    }

    #[cfg(test)]
    pub(crate) async fn replace_history(
        &self,
        items: Vec<ResponseItem>,
        reference_context_item: Option<TurnContextItem>,
    ) {
        let mut state = self.state.lock().await;
        state.replace_history(items, reference_context_item);
    }

    pub(crate) async fn replace_compacted_history<'a>(
        &self,
        mut items: Vec<ResponseItemEnvelope>,
        reference_context_item: TurnContextItem,
        world_state_baseline: WorldStateSnapshot,
        rejected_audio_file_ids: std::collections::BTreeSet<String>,
        installation: impl Into<CompactedHistoryInstallation<'a>>,
    ) -> bool {
        let installation = installation.into();
        let (compaction_model_hash, trace) = match &installation {
            CompactedHistoryInstallation::Complete(metadata, trace) => {
                (Some(&metadata.compaction_model_hash), *trace)
            }
            CompactedHistoryInstallation::Prefix(prefix) => {
                (Some(&prefix.model_info.comp_hash), None)
            }
            // Audio compaction retains existing encrypted summaries and their producer hashes.
            CompactedHistoryInstallation::AudioBudget { .. } => (None, None),
        };
        if let Some(compaction_model_hash) = compaction_model_hash
            && let Some(checkpoint) = items.iter_mut().rev().find(|envelope| {
                matches!(
                    envelope.item,
                    ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                )
            })
        {
            checkpoint
                .metadata
                .get_or_insert_default()
                .compaction_model_hash = compaction_model_hash.clone();
        }
        // Wait for accepted updates to finish persisting, then keep later updates from
        // overtaking the current settings snapshot while its checkpoint is written.
        let _settings_guard = thread_settings::acquire_persistence_lock(self).await;
        let observation_clock_floor_ms = match &self.realtime_history {
            Some(history) => history.lock().await.observation_clock.floor_ms(),
            None => None,
        };
        let (compacted_item, world_state_baseline, started_item) = {
            let mut state = self.state.lock().await;
            let complete_replacement =
                matches!(&installation, CompactedHistoryInstallation::Complete(..));
            let replacement = match installation {
                CompactedHistoryInstallation::AudioBudget { snapshot, step } => {
                    if !state.history.same_audio_input(snapshot) {
                        return false;
                    }
                    let (window_number, window_ids) = state.advance_auto_compact_window();
                    // Audio eviction retains the prompt, including its old window identity.
                    if step.turn.config.history_notes().enabled() {
                        items.retain(|entry| !TokenBudgetContext::is_window_hint(&entry.item));
                        items.push(
                            TokenBudgetContext::render_for_step(
                                step,
                                window_ids.clone(),
                                Vec::new(),
                            )
                            .into(),
                        );
                    }
                    CompactedHistoryReplacement {
                        items,
                        world_state_baseline,
                        metadata: CompactedHistoryMetadata {
                            input_goal_ids: Default::default(),
                            message: String::new(),
                            window_number,
                            window_ids,
                            compaction_response_id: None,
                            compaction_model_hash: None,
                            reviewer_compaction_hash: None,
                        },
                        started_item: None,
                    }
                }
                CompactedHistoryInstallation::Complete(metadata, _) => {
                    let mut world_state_baseline = world_state_baseline;
                    if let Some(previous) = state.history.world_state_baseline() {
                        world_state_baseline.retain_input_context(previous);
                    }
                    CompactedHistoryReplacement {
                        items,
                        world_state_baseline,
                        metadata,
                        started_item: None,
                    }
                }
                CompactedHistoryInstallation::Prefix(prefix) => {
                    let Some(replacement) = prefix.assemble_replacement(
                        &mut state,
                        items,
                        world_state_baseline,
                        self.services.model_client.auth_owner(),
                    ) else {
                        return false;
                    };
                    replacement
                }
            };
            let CompactedHistoryReplacement {
                mut items,
                world_state_baseline,
                metadata,
                started_item,
            } = replacement;
            // History assigns sequences on append and on legacy replay. Only newly
            // rendered context in this replacement should receive a prefix ID.
            let fresh = items.iter_mut().filter(|entry| {
                entry
                    .metadata
                    .as_ref()
                    .and_then(|m| m.history_sequence)
                    .is_none()
            });
            self.context_ids
                .assign_prefix_ids(fresh.map(|entry| &mut entry.item));
            for envelope in &mut items {
                self.assign_missing_response_item_id(&mut envelope.item);
            }
            // Goal edits are published outside the running task. Keep edits accepted after
            // the compaction input snapshot, in their original order, after its replacement.
            if complete_replacement {
                let replacement_goal_ids = crate::context::UserGoalUpdate::message_ids(
                    items.iter().map(|envelope| &envelope.item),
                );
                items.extend(
                    state
                        .history
                        .annotated_items()
                        .iter()
                        .filter(|envelope| {
                            crate::context::UserGoalUpdate::message_text(&envelope.item).is_some()
                                && envelope.item.id().is_some_and(|id| {
                                    !metadata.input_goal_ids.contains(id)
                                        && !replacement_goal_ids.contains(id)
                                })
                        })
                        .cloned(),
                );
            }
            state.history.checkpoint_sampling(&mut items);
            let replacement_history = items.clone();
            state
                .history
                .extend_rejected_audio_file_ids(rejected_audio_file_ids);
            state.replace_annotated_history(
                items,
                Some(reference_context_item.clone()),
                HistoryReplacement::Compaction {
                    reviewer_compaction_hash: metadata.reviewer_compaction_hash,
                },
            );
            state.reasoning_effort_pin = ReasoningEffortPin::UseFirstRequest;
            state
                .history
                .set_world_state_baseline(world_state_baseline.clone());
            let resume_metadata = CompactionResumeMetadata {
                observation_clock_floor_ms,
                ..self.compaction_resume_metadata(&state)
            };
            let compacted_item = CompactedItem {
                message: metadata.message,
                replacement_history: Some(replacement_history),
                guardian_history: guardian_checkpoint::guardian_history_checkpoint(&state),
                retained_context: Some(state.history.retained_context().clone()),
                mcp_resource_origins: self.services.mcp_runtime.resource_origin_checkpoint(),
                window_number: Some(metadata.window_number),
                first_window_id: Some(metadata.window_ids.first_window_id),
                previous_window_id: metadata.window_ids.previous_window_id,
                window_id: Some(metadata.window_ids.window_id),
                compaction_response_id: metadata.compaction_response_id,
                latest_token_usage_record: state.latest_token_usage_record.clone(),
                resume_metadata: Some(resume_metadata),
            };
            (compacted_item, world_state_baseline, started_item)
        };

        // Use the replacement captured under the state lock, including goal edits retained
        // by the installer. A later edit or token recomputation cannot change this checkpoint.
        if let Some((trace, input)) = trace
            && let Some(replacement) = &compacted_item.replacement_history
        {
            trace.record_local_install(
                input.raw_items(),
                replacement.iter().map(|entry| &entry.item),
            );
        }

        if let Some((turn_context, item)) = started_item {
            // The prefix is now known to be valid; announce the install before checkpoint I/O.
            self.emit_turn_item_started(turn_context, item).await;
        }
        let world_state_item = WorldStateItem::full(world_state_baseline.into_object());
        let rollout_items = [
            RolloutItem::Compacted(Box::new(compacted_item)),
            RolloutItem::WorldState(world_state_item),
            RolloutItem::TurnContext(reference_context_item),
            // The frozen turn context must not override current settings in persisted metadata.
            RolloutItem::EventMsg(thread_settings::applied_event(self).await),
        ];
        self.persist_rollout_items(&rollout_items).await;
        {
            let mut state = self.state.lock().await;
            state.queue_pending_session_start_source(codex_hooks::SessionStartSource::Compact);
        }
        true
    }

    fn preserve_parent_tool_declarations(&self) -> bool {
        // Only prediction forks and thread/sample set this marker when they disable MCP.
        self.enabled(Feature::PredictionPreserveParentTools)
            && self
                .services
                .thread_extension_data
                .get::<crate::McpServersDisabled>()
                .is_some()
    }

    pub fn enabled(&self, feature: Feature) -> bool {
        self.features.enabled(feature)
    }

    pub(crate) fn features(&self) -> ManagedFeatures {
        self.features.clone()
    }

    pub(crate) async fn collaboration_mode(&self) -> CollaborationMode {
        let state = self.state.lock().await;
        state
            .session_configuration
            .step_settings
            .collaboration_mode
            .clone()
    }

    pub(crate) fn multi_agent_version(&self) -> Option<MultiAgentVersion> {
        self.multi_agent_version.get().copied()
    }

    pub(crate) fn set_multi_agent_version_if_unset(
        &self,
        multi_agent_version: MultiAgentVersion,
    ) -> MultiAgentVersion {
        *self.multi_agent_version.get_or_init(|| multi_agent_version)
    }

    pub(crate) fn resolve_multi_agent_version_for_model(
        &self,
        model_info: &ModelInfo,
        config: &Config,
    ) -> MultiAgentVersion {
        if let Some(multi_agent_version) = self.multi_agent_version() {
            return config.multi_agent_version_for_model(Some(multi_agent_version));
        }

        let selected = config.multi_agent_version_for_model(model_info.multi_agent_version);

        self.set_multi_agent_version_if_unset(selected)
    }

    #[tracing::instrument(level = "trace", skip_all, fields(item_count = items.len()))]
    async fn send_raw_response_items(&self, sub_id: &str, items: &[ResponseItem]) {
        for item in items {
            self.services
                .rollout_thread_trace
                .record_history_item_accepted(sub_id, item, /*source_tool_call_id*/ None);
            self.send_event_raw(Event {
                id: sub_id.to_owned(),
                msg: EventMsg::RawResponseItem(RawResponseItemEvent { item: item.clone() }),
            })
            .await;
        }
    }

    async fn build_turn_context_contribution_items(
        &self,
        step_context: &StepContext,
    ) -> Vec<ResponseItem> {
        let turn_context = step_context.turn.as_ref();
        let mut developer_sections = Vec::new();
        let context_contributors = self.services.extensions.context_contributors().to_vec();

        for contributor in &context_contributors {
            for fragment in contributor
                .contribute_turn_context(TurnContextContributionInput {
                    thread_id: self.thread_id(),
                    turn_id: turn_context.sub_id.as_str(),
                    session_store: &self.services.session_extension_data,
                    thread_store: &self.services.thread_extension_data,
                    turn_store: turn_context.extension_data.as_ref(),
                    model_context_window: step_context.settings.model_info.usable_context_window(),
                })
                .await
            {
                developer_sections.push(fragment.into());
            }
        }

        crate::context_manager::updates::build_rendered_message(developer_sections)
            .into_iter()
            .collect()
    }

    /// Normally both inputs come from the same step. Async compaction uses the prefix's
    /// world state so later state updates can stay in history unchanged.
    /// Returns rendered items with placement preserved for the caller's history layout.
    pub(crate) async fn build_initial_context_with_world_state(
        &self,
        step_context: &StepContext,
        world_state: &WorldState,
    ) -> (Vec<WorldStateUpdate>, WorldStateSnapshot) {
        let (prepared, snapshot) = self
            .prepare_initial_context(step_context, world_state)
            .await;
        let ids = self.state.lock().await.auto_compact_window_ids().clone();
        let (prefix, items) = prepared.render(step_context, ids);
        let updates = prefix
            .into_iter()
            .map(WorldStateUpdate::prefix_item)
            .chain(items.into_iter().map(WorldStateUpdate::item))
            .collect();
        (updates, snapshot)
    }

    pub(crate) async fn prepare_initial_context(
        &self,
        step_context: &StepContext,
        world_state: &WorldState,
    ) -> (PreparedInitialContext, WorldStateSnapshot) {
        let (snapshot, updates) = world_state.render_full_with_host_roster().await;
        let turn_context = step_context.turn.as_ref();
        let mut developer_sections = Vec::<RenderedFragment>::with_capacity(8);
        let mut contextual_user_sections = Vec::<RenderedFragment>::with_capacity(2);
        let mut standalone_items = Vec::<ResponseItem>::new();
        let mut context_window_hints = Vec::new();
        let separate_guardian_developer_message =
            crate::guardian::is_basic_session_source(&turn_context.session_source);
        // Keep the guardian policy prompt out of the aggregated developer bundle so it
        // stays isolated as its own top-level developer message for guardian subagents.
        if !separate_guardian_developer_message
            && let Some(developer_instructions) = turn_context.developer_instructions.as_deref()
            && !developer_instructions.is_empty()
        {
            developer_sections
                .push(DeveloperInstructions::new(developer_instructions).render_fragment());
        }
        let step_candidates = step_context.extension_data.get::<ToolSuggestCandidates>();
        // Prompt-only recommendations have no install handler to capture candidates for the step.
        let prompt_only_candidates = if self.isolation
            != codex_extension_api::SessionIsolation::Explicit
            && !tool_suggest_enabled(turn_context)
            && turn_context
                .config
                .features
                .plugin_recommendations_enabled()
        {
            let started_at = std::time::Instant::now();
            let recommendations = PreparedToolRecommendations::load(self, turn_context).await;
            turn_context.session_telemetry.record_duration(
                "codex.initial_context.plugin_recommendations_wait_ms",
                started_at.elapsed(),
                &[],
            );
            match recommendations {
                PreparedToolRecommendations::Endpoint(tools) => Some(tools),
                PreparedToolRecommendations::Legacy(_) => None,
            }
        } else {
            None
        };
        let recommended_plugin_candidates = step_candidates
            .as_deref()
            .map(|candidates| candidates.tools.as_slice())
            .or(prompt_only_candidates.as_deref());
        let context_contributors = self.services.extensions.context_contributors().to_vec();
        for contributor in &context_contributors {
            for fragment in contributor
                .contribute_thread_context(
                    &self.services.session_extension_data,
                    &self.services.thread_extension_data,
                    &step_context.extension_data,
                )
                .await
            {
                match fragment.slot() {
                    PromptSlot::ContextWindow => {
                        context_window_hints.push(fragment.into_content());
                    }
                    PromptSlot::DeveloperPolicy | PromptSlot::DeveloperCapabilities => {
                        developer_sections.push(fragment.into());
                    }
                }
            }
        }
        for contributor in &context_contributors {
            for fragment in contributor
                .contribute_turn_context(TurnContextContributionInput {
                    thread_id: self.thread_id(),
                    turn_id: turn_context.sub_id.as_str(),
                    session_store: &self.services.session_extension_data,
                    thread_store: &self.services.thread_extension_data,
                    turn_store: turn_context.extension_data.as_ref(),
                    model_context_window: step_context.settings.model_info.usable_context_window(),
                })
                .await
            {
                developer_sections.push(fragment.into());
            }
        }
        // This is full-context metadata. Steady-state context diffs should not re-emit it.
        let mut hints = if step_context.needs_window_identity() {
            // Only legacy configurations use MCP hints. A failed native fetch never falls back.
            let config = &turn_context.config;
            if step_context.token_budget_enabled()
                && !config.history_notes().notes
                && config.tool_registry.notes == Default::default()
                && let Some((text, source_tool_namespace)) = self
                    .services
                    .mcp_runtime
                    .latest_call_tool(
                        "notes",
                        "thread_hint",
                        /*environment_id*/ None,
                        /*arguments*/ None,
                        Some(serde_json::json!({
                            "threadId": self.thread_id().to_string(),
                        })),
                        /*requested_timeout*/ None,
                        McpToolStartup::Wait,
                    )
                    .await
                    .ok()
                    .and_then(|call| {
                        let text = call
                            .result
                            .content
                            .iter()
                            .filter_map(|content| {
                                content.get("text").and_then(serde_json::Value::as_str)
                            })
                            .filter(|text| !text.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        (!text.is_empty()).then_some((text, call.source_tool_namespace))
                    })
            {
                context_window_hints.push(AnnotatedContent::text(
                    text,
                    ContentItemKind("notes.thread_hint".to_string()),
                    ContentItemMetadata::tool(source_tool_namespace.map(Into::into)),
                ));
            }
            Some(context_window_hints)
        } else {
            None
        };
        let mut window_hint = None;
        let (mut prefix, context) = split_prefix_updates(updates);
        let mut items = Vec::with_capacity(4);
        let mut context = context.into_iter();
        // Keep the initial-context grouping within each fragment run, but never across an item.
        loop {
            let mut next_item = None;
            // Render the active mode after the usage hint so it can override that hint.
            let mut initial_multi_agent_mode = None;
            let mut managed_developer_instructions = None;
            for update in context.by_ref() {
                let fragment = match update.content.into_fragment() {
                    Ok(fragment) => fragment,
                    Err(item) => {
                        next_item = Some(*item);
                        break;
                    }
                };
                match fragment.role() {
                    "developer"
                        if fragment.markers().0 == ModelSwitchInstructions::type_markers().0 =>
                    {
                        // New-model instructions must precede the rest of the developer context.
                        developer_sections.insert(0, fragment.render_fragment());
                    }
                    "developer" if fragment.markers().0 == MULTI_AGENT_MODE_OPEN_TAG => {
                        initial_multi_agent_mode = Some(fragment);
                    }
                    "developer"
                        if fragment.markers().0
                            == ManagedDeveloperInstructions::type_markers().0 =>
                    {
                        managed_developer_instructions = Some(fragment);
                    }
                    "developer"
                        if fragment.markers().0 == MultiAgentRoleInstructions::type_markers().0 =>
                    {
                        standalone_items.push(fragment.render_fragment().into());
                    }
                    "developer"
                        if update.placement == Placement::Standalone
                            && fragment.markers().0.is_empty() =>
                    {
                        standalone_items.push(fragment.render_fragment().into());
                    }
                    "developer" => developer_sections.push(fragment.render_fragment()),
                    "user" => contextual_user_sections.push(fragment.render_fragment()),
                    _ => {}
                }
            }

            if next_item.is_none()
                && let Some(recommended_plugins) =
                    recommended_plugin_candidates.and_then(|plugins| {
                        RecommendedPluginsInstructions::from_plugins(
                            plugins,
                            &ResolvedModelMessages::from_model(&step_context.settings.model_info)
                                .plugin_recommendations(),
                        )
                    })
            {
                developer_sections.push(recommended_plugins.render_fragment());
            }

            if let Some(developer_message) = crate::context_manager::updates::build_rendered_message(
                std::mem::take(&mut developer_sections),
            ) {
                items.push(developer_message);
            }
            // The window hint is the first standalone item in the first fragment run.
            if let Some(hints) = hints.take() {
                window_hint = Some(PreparedWindowHint {
                    index: items.len(),
                    hints,
                });
            }
            items.append(&mut standalone_items);
            if let Some(initial_multi_agent_mode) = initial_multi_agent_mode
                && let Some(message) =
                    crate::context_manager::updates::build_rendered_message(vec![
                        initial_multi_agent_mode.render_fragment(),
                    ])
            {
                items.push(message);
            }
            if let Some(contextual_user_message) =
                crate::context_manager::updates::build_rendered_message(std::mem::take(
                    &mut contextual_user_sections,
                ))
            {
                items.push(contextual_user_message);
            }
            // Emit the guardian policy prompt as a separate developer item so the guardian
            // subagent sees a distinct, easy-to-audit instruction block.
            if next_item.is_none()
                && separate_guardian_developer_message
                && let Some(developer_instructions) = turn_context.developer_instructions.as_deref()
                && !developer_instructions.is_empty()
                && let Some(guardian_developer_message) =
                    crate::context_manager::updates::build_rendered_message(vec![
                        GuardianPolicy::new(developer_instructions).render_fragment(),
                    ])
            {
                items.push(guardian_developer_message);
            }
            if let Some(managed_developer_instructions) = managed_developer_instructions
                && let Some(message) =
                    crate::context_manager::updates::build_rendered_message(vec![
                        managed_developer_instructions.render_fragment(),
                    ])
            {
                items.push(message);
            }

            if let Some(item) = next_item {
                items.push(item);
            } else {
                break;
            }
        }
        // New context windows and compaction install these items directly into replacement history.
        for item in prefix.iter_mut().chain(&mut items) {
            item.set_turn_id_if_missing(&turn_context.sub_id);
        }
        let context = PreparedInitialContext {
            prefix,
            items,
            window_hint,
        };
        (context, snapshot)
    }

    pub(crate) async fn persist_rollout_items(&self, items: &[RolloutItem]) -> bool {
        Self::append_rollout_items(
            self.live_thread(),
            &self.services.local_agent_runtime,
            self.thread_id,
            items,
        )
        .await
    }

    #[tracing::instrument(name = "persist_rollout_items", level = "trace", skip_all, fields(item_count = items.len()))]
    async fn append_rollout_items(
        live_thread: Option<&LiveThread>,
        runtime: &crate::agent::control::LocalAgentRuntime,
        thread_id: ThreadId,
        items: &[RolloutItem],
    ) -> bool {
        if let Some(live_thread) = live_thread
            && let Err(e) = live_thread.append_items(items).await
        {
            error!("failed to record rollout items: {e:#}");
            if runtime.suspension_root().is_some() {
                runtime.record_shutdown_failure(
                    crate::thread_manager::AgentTreeShutdownFailure::operation_failed(
                        "tree_suspension",
                        "append_history",
                        Some(thread_id),
                        crate::thread_manager::thread_store_error_kind(&e),
                    ),
                );
            }
            return false;
        }
        true
    }

    pub(crate) async fn clone_history(&self) -> ContextManager {
        let state = self.state.lock().await;
        state.clone_history()
    }

    /// Captures the history lifetime without exposing mutable session state.
    pub(crate) async fn history_reset(&self) -> (u64, CancellationToken) {
        let state = self.state.lock().await;
        (
            state.history.reset_version,
            state.history_reset.child_token(),
        )
    }

    pub(crate) async fn conversation_history_snapshot(
        &self,
    ) -> Arc<dyn ConversationHistorySnapshot> {
        let state = self.state.lock().await;
        state.history.conversation_history_snapshot()
    }

    pub(crate) async fn current_window_id(&self) -> String {
        self.current_window().await.0
    }

    pub(crate) async fn current_window(&self) -> (String, u64, ContextWindowId) {
        let state = self.state.lock().await;
        self.current_window_from_state(&state)
    }

    pub(crate) fn current_window_from_state(
        &self,
        state: &SessionState,
    ) -> (String, u64, ContextWindowId) {
        let thread_id = self.thread_id;
        let window_number = state.auto_compact_window_number();
        let context_window_id = state.auto_compact_window_ids().window_id.clone();
        (
            format!("{thread_id}:{window_number}"),
            window_number,
            context_window_id,
        )
    }

    pub(crate) async fn advance_auto_compact_window(&self) -> (u64, AutoCompactWindowIds) {
        let mut state = self.state.lock().await;
        state.advance_auto_compact_window()
    }

    pub(crate) fn allows_auto_compaction(&self) -> bool {
        self.services
            .thread_extension_data
            .get::<compact::AutoCompactionDisabled>()
            .is_none()
    }

    pub(crate) async fn start_new_context_window(
        &self,
        step_context: &StepContext,
        world_state: Arc<WorldState>,
        trace: &CompactionTraceContext,
    ) {
        let turn_context = step_context.turn.as_ref();
        let history = self.clone_history().await;
        let input_goal_ids = crate::context::UserGoalUpdate::message_ids(history.raw_items());
        let mut retained_client_items = crate::compact_remote_v2::retained_client_items(
            history.annotated_items(),
            &history.file_audio_durations,
            ResponseItemEnvelope::is_always_retained,
            Some(&turn_context.config.features),
        );
        crate::context::world_state::ActiveInputContext::from_history(&history)
            .retain(history.annotated_items(), &mut retained_client_items);
        let (prepared, world_state_snapshot) = self
            .prepare_initial_context(step_context, &world_state)
            .await;
        let (window_number, window_ids) = self.state.lock().await.start_new_context_window();
        let (prefix, context) = prepared.render(step_context, window_ids.clone());
        let context_items = prefix
            .into_iter()
            .chain(context)
            .map(ResponseItemEnvelope::new)
            .chain(retained_client_items.into_values())
            .collect();
        let turn_context_item = step_context.to_turn_context_item();
        self.replace_compacted_history(
            context_items,
            turn_context_item,
            world_state_snapshot,
            /*rejected_audio_file_ids*/ Default::default(),
            CompactedHistoryInstallation::Complete(
                CompactedHistoryMetadata {
                    input_goal_ids,
                    message: String::new(),
                    window_number,
                    window_ids,
                    compaction_response_id: None,
                    compaction_model_hash: None,
                    reviewer_compaction_hash: None,
                },
                Some((trace, &history)),
            ),
        )
        .await;
        self.recompute_token_usage(turn_context).await;
    }

    pub(crate) async fn reference_context_item(&self) -> Option<TurnContextItem> {
        let state = self.state.lock().await;
        state.reference_context_item()
    }

    /// Persist the latest turn context snapshot for the first real user turn and for
    /// steady-state turns that emit model-visible context updates.
    ///
    /// When the reference snapshot is missing, this injects full initial context. Otherwise, it
    /// emits only context diffs.
    ///
    /// If full context is injected and a model switch occurred, this prepends the
    /// `<model_switch>` developer message so model-specific instructions are not lost.
    ///
    /// This is the normal runtime path that establishes a new `reference_context_item`.
    /// Compaction also establishes that reference when it installs full initial context
    /// into replacement history. Live world-state changes may
    /// independently advance their in-memory baseline within a turn.
    ///
    /// With `with_input`, record AGENTS.md and its grouped environment context
    /// after the accepted submission's additional context.
    #[instrument(level = "trace", skip_all)]
    pub(crate) async fn record_step_context(
        &self,
        step_context: &StepContext,
        with_input: bool,
    ) -> CodexResult<Arc<WorldState>> {
        let previous = loop {
            if let Some(previous) = self.reference_context_item().await {
                break previous;
            }
            if let Some(world_state) = self
                .try_publish_initial_context(step_context, with_input)
                .await?
            {
                return Ok(world_state);
            }
            // Another publisher installed the prefix. Render this turn against its baseline.
        };
        let mut world_state = self
            .build_world_state_for_step(step_context, /*new_window*/ false)
            .await?;
        world_state.with_input = with_input;
        let (snapshot, mut fragments, world_state_item) = self
            .state
            .lock()
            .await
            .history
            .render_step_world_state(&world_state);
        world_state.resolve_host_roster(&mut fragments).await;
        world_state.prepare_input_roster().await;
        let items = crate::context_manager::updates::merge_world_state_updates(fragments);
        let world_state = Self::share_step_context(step_context, world_state);
        self.state
            .lock()
            .await
            .history
            .set_world_state_baseline(snapshot);
        self.publish_step_context(step_context, items, world_state_item, Some(&previous))
            .await;
        Ok(world_state)
    }

    /// Render before acquiring the publication permit so extension and host reads can progress concurrently.
    /// Only the winner appends the prefix and publishes its world-state and turn checkpoints.
    async fn try_publish_initial_context(
        &self,
        step_context: &StepContext,
        with_input: bool,
    ) -> CodexResult<Option<Arc<WorldState>>> {
        let mut world_state = self
            .build_world_state_for_step(step_context, /*new_window*/ true)
            .await?;
        world_state.with_input = with_input;
        let (updates, snapshot) = self
            .build_initial_context_with_world_state(step_context, &world_state)
            .await;
        world_state.prepare_input_roster().await;
        let _permit = self
            .initial_context_publication
            .acquire()
            .await
            .map_err(|err| CodexErr::Fatal(format!("cannot publish initial context: {err}")))?;
        if self.reference_context_item().await.is_some() {
            return Ok(None);
        }
        let world_state = Self::share_step_context(step_context, world_state);
        let mut items = crate::context_manager::updates::merge_world_state_updates(updates);
        {
            let mut state = self.state.lock().await;
            // Recovery may need to append full instructions after a surviving prefix.
            if state.history.annotated_items().is_empty() {
                self.context_ids.assign_prefix_ids(items.iter_mut());
            }
            state.history.set_world_state_baseline(snapshot.clone());
        }
        self.publish_step_context(
            step_context,
            items,
            Some(WorldStateItem::full(snapshot.into_object())),
            /*previous*/ None,
        )
        .await;
        Ok(Some(world_state))
    }

    fn share_step_context(step: &StepContext, mut state: WorldState) -> Arc<WorldState> {
        let with_input = std::mem::take(&mut state.with_input);
        if let Some(deferred) = state.deferred.take() {
            step.turn.extension_data.insert(deferred);
        }
        let state = Arc::new(state);
        if with_input {
            step.turn.extension_data.insert_arc(Arc::clone(&state));
        }
        state
    }

    async fn publish_step_context(
        &self,
        step_context: &StepContext,
        mut context_items: Vec<ResponseItem>,
        world_state_item: Option<WorldStateItem>,
        previous: Option<&TurnContextItem>,
    ) {
        let turn_context = step_context.turn.as_ref();
        let turn_context_item = step_context.to_turn_context_item();
        let turn_context_changed = previous != Some(&turn_context_item);
        let should_inject_full_context = previous.is_none();
        if !should_inject_full_context && turn_context_changed {
            context_items.extend(
                self.build_turn_context_contribution_items(step_context)
                    .await,
            );
        }
        // A snapshot can change without producing model-visible or TurnContext updates.
        let only_world_state_changed = !turn_context_changed && context_items.is_empty();
        if only_world_state_changed && world_state_item.is_none() {
            return;
        }
        if !context_items.is_empty() {
            self.record_conversation_items(
                turn_context,
                &step_context.settings.model_info,
                &context_items,
            )
            .await;
        }
        // Persist state only after any model-visible context generated from it.
        if let Some(world_state_item) = world_state_item {
            self.persist_rollout_items(&[RolloutItem::WorldState(world_state_item)])
                .await;
        }
        // A snapshot-only change does not require a duplicate TurnContext record.
        if only_world_state_changed {
            return;
        }
        // TurnContext records what ran and also seeds resume metadata. Checkpoint
        // the durable settings on the first turn (which may use executor-owned
        // permissions) and while a temporary effort differs from what should resume.
        let checkpoint = should_inject_full_context
            || turn_context
                .initial_settings
                .selected()
                .effort_before_override
                .is_some();
        let _settings_guard = if checkpoint {
            Some(thread_settings::acquire_persistence_lock(self).await)
        } else {
            None
        };
        let mut rollout_items = vec![RolloutItem::TurnContext(turn_context_item.clone())];
        if checkpoint {
            rollout_items.push(RolloutItem::EventMsg(
                thread_settings::applied_event(self).await,
            ));
        }
        self.persist_rollout_items(&rollout_items).await;

        // Advance the persisted-settings baseline even when this turn emitted no model-visible
        // context items.
        let mut state = self.state.lock().await;
        state.set_reference_context_item(Some(turn_context_item));
    }

    /// Record reported spending without changing the context baseline or estimating usage.
    pub(crate) async fn record_incomplete_response_usage(
        &self,
        turn_context: &TurnContext,
        sampling_settings: Option<&ResolvedStepSettings>,
        incomplete: &ResponseIncompleteError,
        charge: crate::client_common::SamplingCharge,
    ) {
        if let Some(response_id) = &incomplete.response_id {
            self.record_response_token_usage(
                turn_context,
                sampling_settings,
                response_id,
                incomplete.token_usage.as_ref(),
                /*incomplete_error*/ true,
            )
            .await;
        }
        // Accounting may exhaust the budget; keep the original incomplete-response reason.
        let _ = self
            .record_token_usage_info(
                turn_context,
                sampling_settings.unwrap_or(&turn_context.initial_settings),
                crate::client_common::SamplingUsage {
                    provider: incomplete.token_usage.clone(),
                    charge,
                },
                TokenUsageContext::SpendingOnly,
            )
            .await;
    }

    pub(crate) async fn update_token_usage_info(
        &self,
        turn_context: &TurnContext,
        usage: crate::client_common::SamplingUsage,
        includes_reasoning: bool,
    ) -> CodexResult<()> {
        let result = self
            .record_token_usage_info(
                turn_context,
                &turn_context.initial_settings,
                usage,
                TokenUsageContext::Sampling {
                    includes_reasoning,
                    input_item_count: 0,
                },
            )
            .await;
        self.send_token_count_event(turn_context).await;
        result
    }

    pub(crate) async fn record_observed_response_completed(
        &self,
        turn_context: &TurnContext,
        sampling_settings: Option<&ResolvedStepSettings>,
        response_id: &str,
        usage: Option<&TokenUsage>,
        usage_metadata: Option<&ResponseUsageMetadata>,
    ) {
        self.send_event(
            turn_context,
            EventMsg::RawResponseCompleted(RawResponseCompletedEvent {
                response_id: response_id.to_string(),
                guardian: None,
                token_usage: usage.cloned(),
                usage_metadata: usage_metadata.cloned(),
            }),
        )
        .await;
        self.record_response_token_usage(
            turn_context,
            sampling_settings,
            response_id,
            usage,
            /*incomplete_error*/ false,
        )
        .await;
    }

    pub(crate) async fn record_response_token_usage(
        &self,
        turn_context: &TurnContext,
        sampling_settings: Option<&ResolvedStepSettings>,
        response_id: &str,
        usage: Option<&TokenUsage>,
        incomplete_error: bool,
    ) {
        let Some(usage) = usage else {
            return;
        };
        time_reminder::record_cost_usage(turn_context, sampling_settings, usage);
        let record = self.state.lock().await.record_token_usage(
            self.thread_id,
            turn_context,
            self.session_id(),
            response_id.to_string(),
            sampling_settings.map(|settings| settings.model_info.slug.as_str()),
            usage,
        );
        if let Some(model) = &record.model {
            self.forward_guardian_usage(turn_context, model, response_id, usage, incomplete_error)
                .await;
        }
        self.persist_rollout_items(&[RolloutItem::TokenUsageRecord(record)])
            .await;
    }

    pub(crate) async fn forward_guardian_usage(
        &self,
        turn_context: &TurnContext,
        model: &str,
        response_id: &str,
        usage: &TokenUsage,
        incomplete_error: bool,
    ) {
        if let Some(parent) = self
            .services
            .thread_extension_data
            .get::<crate::guardian_review::GuardianParent>()
            && let Some(parent_turn_id) = turn_context.turn_metadata_state.parent_turn_id()
            && let Some(session) = parent.0.upgrade()
        {
            let attribution = codex_protocol::protocol::GuardianResponseAttribution {
                parent_turn_id,
                model: model.to_owned(),
                incomplete_error,
            };
            let item = crate::guardian_review::guardian_usage_item(
                attribution,
                response_id.to_owned(),
                usage.clone(),
            );
            // Let the parent finish the write without delaying the review verdict.
            if let Some(write) = session.track_code_mode_message() {
                session.start_review_write(vec![item], write, /*settings*/ None);
            } else {
                session.persist_rollout_items(&[item]).await;
            }
        }
    }

    pub(crate) async fn record_token_usage_info(
        &self,
        turn_context: &TurnContext,
        settings: &ResolvedStepSettings,
        usage: crate::client_common::SamplingUsage,
        context: TokenUsageContext,
    ) -> CodexResult<()> {
        let token_info = if let Some(token_usage) = usage.provider.as_ref() {
            let token_info = {
                let mut state = self.state.lock().await;
                match context {
                    TokenUsageContext::Sampling {
                        includes_reasoning,
                        input_item_count,
                    } => {
                        state.update_token_info_from_usage(
                            token_usage,
                            turn_context.model_context_window(),
                            includes_reasoning,
                            input_item_count,
                        );
                        if matches!(
                            turn_context.config.model_auto_compact_token_limit_scope,
                            AutoCompactTokenLimitScope::BodyAfterPrefix
                        ) {
                            state.ensure_auto_compact_window_server_prefill_from_usage(token_usage);
                        }
                        state.token_info()
                    }
                    TokenUsageContext::SpendingOnly => {
                        let mut info = state.token_info().unwrap_or(TokenUsageInfo {
                            total_token_usage: TokenUsage::default(),
                            last_usage_includes_reasoning: None,
                            last_token_usage: TokenUsage::default(),
                            model_context_window: turn_context.model_context_window(),
                        });
                        info.total_token_usage.add_assign(token_usage);
                        state.set_token_info(Some(info.clone()));

                        // Contributors receive the reported usage; stored context stays unchanged.
                        info.last_token_usage = token_usage.clone();
                        info.last_usage_includes_reasoning = None;
                        info.model_context_window = turn_context
                            .model_context_window()
                            .or(info.model_context_window);
                        Some(info)
                    }
                }
            };
            let turn_state = self.turn_state_for(turn_context).await;
            if let Some(turn_state) = turn_state {
                turn_state.lock().await.token_usage_by_model.record(
                    settings.selected_collaboration_mode().model(),
                    settings.telemetry(&turn_context.session_telemetry),
                    token_usage,
                );
            }
            token_info
        } else {
            None
        };
        let budget_result = self
            .record_rollout_budget_usage(&turn_context.sub_id, &usage)
            .await;
        if let Some(token_info) = token_info.as_ref() {
            for contributor in self.services.extensions.token_usage_contributors() {
                contributor
                    .on_token_usage(
                        &self.services.session_extension_data,
                        &self.services.thread_extension_data,
                        turn_context.extension_data.as_ref(),
                        token_info,
                    )
                    .await;
            }
        }
        budget_result
    }

    pub(crate) async fn recompute_token_usage(&self, turn_context: &TurnContext) {
        let history = self.clone_history().await;
        let base_instructions = self.get_base_instructions().await;
        let Some(estimated_total_tokens) =
            history.estimate_token_count_with_base_instructions(&base_instructions)
        else {
            return;
        };
        {
            let mut state = self.state.lock().await;
            let mut info = state.token_info().unwrap_or(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_usage_includes_reasoning: None,
                last_token_usage: TokenUsage::default(),
                model_context_window: None,
            });

            info.last_token_usage = TokenUsage {
                input_tokens: 0,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 0,
                reasoning_output_tokens: 0,
                total_tokens: estimated_total_tokens.max(0),
                codex_rollout_budget_units: None,
            };

            if let Some(model_context_window) = turn_context.model_context_window() {
                info.model_context_window = Some(model_context_window);
            }

            // The local estimate already includes every retained reasoning item.
            info.last_usage_includes_reasoning = Some(true);
            state
                .history
                .set_token_info_with_boundary(Some(info), history.raw_items().len());
        }
        self.set_auto_compact_window_estimated_prefill_for_scope(
            turn_context,
            estimated_total_tokens,
        )
        .await;
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn update_rate_limits(
        &self,
        turn_context: &TurnContext,
        new_rate_limits: RateLimitSnapshot,
    ) {
        self.record_rate_limits_info(new_rate_limits).await;
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn record_rate_limits_info(&self, new_rate_limits: RateLimitSnapshot) {
        {
            let mut state = self.state.lock().await;
            state.set_rate_limits(new_rate_limits);
        }
    }

    pub(crate) async fn mcp_dependency_prompted(&self) -> HashSet<String> {
        let state = self.state.lock().await;
        state.mcp_dependency_prompted()
    }

    pub(crate) async fn record_mcp_dependency_prompted<I>(&self, names: I)
    where
        I: IntoIterator<Item = String>,
    {
        let mut state = self.state.lock().await;
        state.record_mcp_dependency_prompted(names);
    }

    pub(crate) async fn send_token_count_event(&self, turn_context: &TurnContext) {
        let (info, rate_limits) = {
            let state = self.state.lock().await;
            state.token_info_and_rate_limits()
        };
        let event = EventMsg::TokenCount(TokenCountEvent { info, rate_limits });
        self.send_event(turn_context, event).await;
    }

    pub(crate) async fn set_total_tokens_full(&self, turn_context: &TurnContext) {
        if let Some(context_window) = turn_context.model_context_window() {
            let mut state = self.state.lock().await;
            state.set_token_usage_full(context_window);
        }
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn record_response_item_and_emit_turn_item(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        mut response_item: ResponseItem,
        file_environment: Option<MessageFileEnvironment>,
    ) {
        self.assign_missing_response_item_id(&mut response_item);
        // Add to conversation history and persist response item to rollout.
        self.record_conversation_items(
            turn_context,
            model_info,
            std::slice::from_ref(&response_item),
        )
        .await;

        // Derive a turn item and emit lifecycle events if applicable.
        if let Some(mut item) = parse_turn_item(&response_item) {
            if let TurnItem::AgentMessage(message) = &mut item {
                message.file_environment = file_environment;
            }
            self.emit_turn_item_started(turn_context, &item).await;
            self.emit_turn_item_completed(turn_context, item).await;
        }
    }

    pub(crate) async fn record_user_prompt_and_emit_turn_item(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        input: &[ResolvedUserInput],
        client_id: Option<String>,
        metadata: UserInputMetadata,
        persist_context: PersistContext,
    ) -> std::io::Result<()> {
        let realtime = match metadata.realtime_handoff_id {
            Some(id) => self.pending_realtime_handoff(id, input).await,
            None => None,
        };
        let display_input = input
            .iter()
            .map(ResolvedUserInput::to_user_input)
            .collect::<Vec<_>>();
        // Emit full prompt telemetry only for inputs selected for recording.
        turn_context.session_telemetry.user_prompt(&display_input);
        let mut user_message_item = UserMessageItem {
            id: metadata
                .user_item_uuid
                .unwrap_or_else(|| self.context_ids.next_turn_item_id())
                .to_string(),
            client_id,
            content: display_input,
        };
        let (mut response_item, user_image_content_indices) =
            Self::response_item_from_user_input_with_image_positions(input);
        if let Some(uuid) = metadata.user_item_uuid {
            // Realtime already advertised this exact Responses ID in its handoff receipt.
            let id = if metadata.realtime_handoff_id.is_some() {
                Some(ResponseItemId::for_admitted_user_input(uuid))
            } else {
                self.context_ids.user_input_response_id(uuid)
            };
            response_item.set_id(id);
        }
        if metadata.origin == codex_history::UserInputOrigin::Heartbeat
            && let ResponseItem::Message {
                content,
                internal_chat_message_metadata_passthrough: Some(metadata),
                ..
            } = &mut response_item
            && matches!(content.as_slice(), [ContentItem::InputText { .. }])
        {
            metadata.content_item_kinds = Some(vec![ContentItemKind(
                codex_history::HEARTBEAT_CONTENT_KIND.to_owned(),
            )]);
        }
        let envelope = ResponseItemEnvelope {
            item: response_item,
            metadata: metadata.acceptance_order.map(|order| CodexHarnessMetadata {
                user_input_order: Some(order),
                ..Default::default()
            }),
        };
        let record_result = async {
            let (items, images) = self
                .prepare_input_items(turn_context, model_info, vec![envelope])
                .await?;
            apply_prepared_image_file_ids(
                &mut user_message_item,
                &items,
                &user_image_content_indices,
            );
            self.record_prepared_items(
                turn_context,
                model_info,
                items,
                images,
                realtime.as_ref().map(DurableRecord::RealtimeHandoff),
                (!input.is_empty())
                    .then_some(InputOrigin::Accepted(metadata.native_realtime_origin)),
            )
            .await
        }
        .await;
        if let Err(error) = record_result {
            if let Some(prepared) = realtime {
                self.reject_realtime_handoff(prepared.id).await;
            }
            return Err(error);
        }
        if metadata.origin.is_user() {
            self.services
                .analytics_events_client
                .track_accepted_user_input(&turn_context.sub_id, metadata.used_dictation);
        }
        // Existing clients use this accepted input item to identify delegated turns.
        // The realtime receipt adds provenance without changing that live contract.
        let turn_item = TurnItem::UserMessage(user_message_item);
        self.emit_turn_item_started(turn_context, &turn_item).await;
        self.emit_turn_item_completed_with_metadata(
            turn_context,
            turn_item,
            /*content_token_count*/ None,
            Some(&metadata.extension_data),
            /*rendering*/ None,
        )
        .await;
        self.ensure_rollout_materialized(persist_context).await;
        Ok(())
    }

    pub(crate) async fn notify_stream_error(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
        codex_error: CodexErr,
    ) {
        let additional_details = codex_error.to_string();
        let codex_error_info = CodexErrorInfo::ResponseStreamDisconnected {
            http_status_code: codex_error.http_status_code_value(),
        };
        let event = EventMsg::StreamError(StreamErrorEvent {
            message: message.into(),
            codex_error_info: Some(codex_error_info),
            additional_details: Some(additional_details),
        });
        self.send_event(turn_context, event).await;
    }

    pub(crate) fn hooks(&self) -> Arc<Hooks> {
        self.services.hooks.load_full()
    }

    pub(crate) fn user_shell(&self) -> Arc<shell::Shell> {
        Arc::clone(&self.services.user_shell)
    }

    pub(crate) async fn current_rollout_path(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(live_thread) = self.live_thread() else {
            return Ok(None);
        };
        live_thread.local_rollout_path().await.map_err(Into::into)
    }

    pub(crate) async fn hook_transcript_path(&self) -> Option<PathBuf> {
        let rollout_path = match self.current_rollout_path().await {
            Ok(Some(path)) => path,
            Ok(None) => return None,
            Err(err) => {
                warn!("{err}");
                return None;
            }
        };
        self.ensure_rollout_materialized(PersistContext::Standard)
            .await;
        Some(rollout_path)
    }

    pub(crate) async fn pending_session_start_source(
        &self,
    ) -> Option<codex_hooks::SessionStartSource> {
        self.state
            .lock()
            .await
            .pending_session_start_sources
            .front()
            .copied()
    }

    pub(crate) async fn take_pending_session_start_source(
        &self,
    ) -> Option<codex_hooks::SessionStartSource> {
        let mut state = self.state.lock().await;
        state.take_pending_session_start_source()
    }

    fn show_raw_agent_reasoning(&self) -> bool {
        self.services.show_raw_agent_reasoning
    }
}

fn apply_prepared_image_file_ids(
    user_message_item: &mut UserMessageItem,
    prepared_items: &[ResponseItemEnvelope],
    user_image_content_indices: &HashMap<usize, usize>,
) {
    // Preparation replaces image slots in place; resize notices are separate messages.
    // Read the references from the original message while retaining UI-only input spans.
    if let Some(ResponseItemEnvelope {
        item: ResponseItem::Message { content, .. },
        ..
    }) = prepared_items.first()
    {
        for (&input_index, &content_index) in user_image_content_indices {
            if let Some(ContentItem::InputImage {
                image: ImageReference::File { file_id },
                ..
            }) = content.get(content_index)
                && let UserInput::Image { detail, .. } | UserInput::LocalImage { detail, .. } =
                    &user_message_item.content[input_index]
            {
                user_message_item.content[input_index] = UserInput::Image {
                    image: ImageReference::File {
                        file_id: file_id.clone(),
                    },
                    detail: *detail,
                };
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_subagent_session_started(
    analytics_events_client: &AnalyticsEventsClient,
    client_metadata: AppServerClientMetadata,
    session_id: SessionId,
    thread_id: ThreadId,
    parent_thread_id: Option<ThreadId>,
    thread_config: ThreadConfigSnapshot,
    subagent_source: SubAgentSource,
    resumed_created_at: Option<DateTime<Utc>>,
) {
    let initialization_mode = if resumed_created_at.is_some() {
        ThreadInitializationMode::Resumed
    } else {
        ThreadInitializationMode::New
    };
    let created_at =
        u64::try_from(resumed_created_at.unwrap_or_else(Utc::now).timestamp()).unwrap_or_default();
    let AppServerClientMetadata {
        client_name,
        client_version,
    } = client_metadata;
    if (client_name.is_none() || client_version.is_none())
        && subagent_source.kind() != crate::guardian::GUARDIAN_REVIEWER_NAME
    {
        tracing::warn!("skipping subagent thread analytics: missing inherited client metadata");
        return;
    }
    let input = SubAgentThreadStartedInput {
        session_id: session_id.to_string(),
        thread_id: thread_id.to_string(),
        parent_thread_id: parent_thread_id.map(|thread_id| thread_id.to_string()),
        forked_from_thread_id: thread_config
            .forked_from_thread_id
            .map(|thread_id| thread_id.to_string()),
        product_client_id: thread_config.originator.clone(),
        client_name,
        client_version,
        model: thread_config.model,
        ephemeral: thread_config.ephemeral,
        thread_source: thread_config.thread_source,
        subagent_source,
        initialization_mode,
        created_at,
    };
    analytics_events_client.track_subagent_thread_started(input);
}

fn validate_hooks_for_fixed_tools(
    hooks: &Hooks,
    policy: &codex_extension_api::ToolPolicy,
    tools: &[DynamicToolSpec],
) -> anyhow::Result<()> {
    let mut names = Vec::new();
    for tool in tools {
        let DynamicToolSpec::Function(tool) = tool else {
            anyhow::bail!("a fixed dynamic tool catalog requires standalone functions");
        };
        let name = ToolName::plain(&tool.name);
        if policy.allows(&name) {
            names.push(crate::tools::registry::function_hook_tool_name(&name));
        }
    }
    let inputs = names
        .iter()
        .flat_map(|name| {
            std::iter::once(name.name()).chain(name.matcher_aliases().iter().map(String::as_str))
        })
        .collect::<Vec<_>>();
    hooks.validate_explicit_session(Some(&inputs))
}

/// Builds hook configuration for one config snapshot, including any enabled plugin hooks.
async fn build_hooks_config(
    config: &Config,
    isolation: codex_extension_api::SessionIsolation,
    plugins_manager: &PluginsManager,
    environment: Option<&TurnEnvironment>,
    disabled_plugin_ids: &[String],
) -> HooksConfig {
    // TODO(anp): Keep the local shell for host hooks when remote environments are also selected.
    let (hook_shell_program, hook_shell_argv) = environment
        .and_then(|environment| environment.shell.as_ref())
        .map(|shell| {
            let mut argv = shell.derive_exec_args("", /*use_login_shell*/ false);
            let program = argv.remove(0);
            let _ = argv.pop();
            (Some(program), argv)
        })
        .unwrap_or_default();
    let mut hooks = HooksConfig {
        managed_only: isolation == codex_extension_api::SessionIsolation::Explicit,
        feature_enabled: config.features.enabled(Feature::CodexHooks),
        bypass_hook_trust: config.bypass_hook_trust,
        config_layer_stack: Some(config.config_layer_stack.clone()),
        shell_program: hook_shell_program,
        shell_args: hook_shell_argv,
        ..Default::default()
    };
    if !hooks.managed_only {
        let plugins_input = config.plugins_config_input();
        let plugin_outcome = plugins_manager
            .plugins_for_config(&plugins_input)
            .await
            .without_plugins(disabled_plugin_ids);
        hooks.legacy_notify_argv = config.notify.clone();
        hooks.plugin_hook_sources = plugin_outcome.effective_plugin_hook_sources();
        hooks.plugin_hook_load_warnings = plugin_outcome.effective_plugin_hook_warnings();
    }
    hooks
}

#[cfg(test)]
#[path = "elicitation_holders_tests.rs"]
mod elicitation_holders_tests;

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[path = "world_state_item_tests.rs"]
mod world_state_item_tests;
