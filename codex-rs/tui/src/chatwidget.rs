//! The main Codex TUI chat surface.
//!
//! `ChatWidget` consumes protocol events, builds and updates history cells, and drives rendering
//! for both the main viewport and overlay UIs.
//!
//! The UI has both committed transcript cells (finalized `HistoryCell`s) and an in-flight active
//! cell (`ChatWidget.active_cell`) that can mutate in place while streaming (often representing a
//! coalesced exec/tool group). The transcript overlay (`Ctrl+T`) renders committed cells plus a
//! cached, render-only live tail derived from the current active cell so in-flight tool calls are
//! visible immediately.
//!
//! The transcript overlay is kept in sync by `App::overlay_forward_event`, which syncs a live tail
//! during draws using `active_cell_transcript_key()` and
//! `active_cell_transcript_hyperlink_lines()`. The
//! cache key is designed to change when the active cell mutates in place or when its transcript
//! output is time-dependent so the overlay can refresh its cached tail without rebuilding it on
//! every draw.
//!
//! The bottom pane exposes a single "task running" indicator that drives the spinner and interrupt
//! hints. This module treats that indicator as derived UI-busy state: it is set while an agent turn
//! is in progress and while MCP server startup is in progress. Those lifecycles are tracked
//! independently (`agent_turn_running` and `mcp_startup_status`) and synchronized via
//! `update_task_running_state`.
//!
//! The running turn owns the status row throughout live assistant text, including
//! the final answer. Message boundaries and stream pacing do not signal completion.
//! Proposed plans still temporarily replace the row and use the footer for Esc.
//!
//! Slash-command parsing lives in the bottom-pane composer, but slash-command acceptance lives
//! here. That split lets the composer stage a recall entry before clearing input while this module
//! records the attempted slash command after dispatch just like ordinary submitted text.
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::app::app_server_requests::ResolvedAppServerRequest;
use crate::app_command::AppCommand;
use crate::app_event::HistoryLookupResponse;
use crate::approval_events::ApplyPatchApprovalRequestEvent;
use crate::approval_events::ExecApprovalRequestEvent;
use crate::backend_id::BackendId;
use crate::bottom_pane::StatusLineItem;
use crate::bottom_pane::StatusLineSetupView;
use crate::bottom_pane::StatusSurfacePreviewData;
use crate::bottom_pane::StatusSurfacePreviewItem;
use crate::bottom_pane::TerminalTitleItem;
use crate::bottom_pane::UserInputRequest;
use crate::git_action_directives::parse_assistant_markdown;
use crate::legacy_core::config::Config;
use crate::legacy_core::config::PermissionProfileSnapshot;
use crate::mention_codec::LinkedMention;
use crate::mention_codec::encode_history_mentions_at_elements;
use crate::model_catalog::ModelCatalog;
use crate::multi_agents;
use crate::multi_agents::AgentMetadata;
use crate::session_state::SessionNetworkProxyRuntime;
use crate::session_state::ThreadSessionState;
use crate::status::RateLimitWindowDisplay;
use crate::status::StatusAccountDisplay;
use crate::status::StatusReport;
use crate::status::format_directory_display;
use crate::status::format_tokens_compact;
use crate::status::rate_limit_snapshot_display_for_limit;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_title::SetTerminalTitleResult;
use crate::terminal_title::clear_terminal_title;
use crate::terminal_title::set_terminal_title;
use crate::text_formatting::proper_join;
use crate::token_usage::TokenUsage;
use crate::token_usage::TokenUsageInfo;
use crate::version::CODEX_CLI_VERSION;
use codex_app_server_client::CloudRecoverySignInChanged;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::AddCreditsNudgeCreditType;
use codex_app_server_protocol::AddCreditsNudgeEmailStatus;
use codex_app_server_protocol::AppSummary;
use codex_app_server_protocol::CodexErrorInfo as AppServerCodexErrorInfo;
use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::CollabAgentToolCallStatus;
use codex_app_server_protocol::CommandExecutionRequestApprovalParams;
use codex_app_server_protocol::CommandExecutionSource as ExecCommandSource;
use codex_app_server_protocol::CreditsSnapshot;
use codex_app_server_protocol::ErrorNotification;
use codex_app_server_protocol::FileChangeRequestApprovalParams;
use codex_app_server_protocol::FileUpdateChange;
use codex_app_server_protocol::GuardianApprovalReviewAction;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ItemStartedNotification;
use codex_app_server_protocol::McpServerElicitationRequest;
use codex_app_server_protocol::McpServerElicitationRequestParams;
use codex_app_server_protocol::McpServerStatusDetail;
use codex_app_server_protocol::ModelVerification as AppServerModelVerification;
use codex_app_server_protocol::RateLimitReachedType;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::RequestId as AppServerRequestId;
use codex_app_server_protocol::ReviewTarget;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::SkillMetadata;
use codex_app_server_protocol::ThreadGoal as AppThreadGoal;
use codex_app_server_protocol::ThreadGoalStatus as AppThreadGoalStatus;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadSettingsUpdatedNotification;
use codex_app_server_protocol::ThreadTokenUsage;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnPlanStepStatus;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_app_server_protocol::WindowsSandboxSetupMode;
use codex_config::Constrained;
use codex_config::ConstraintResult;
use codex_config::types::ApprovalsReviewer;
use codex_config::types::Notifications;
use codex_connectors::AppInfo;
use codex_features::Feature;
use codex_git_utils::current_branch_name;
use codex_git_utils::get_git_repo_root;
use codex_git_utils::local_git_branches;
use codex_git_utils::recent_commits;
use codex_otel::RuntimeMetricsSummary;
use codex_otel::SessionTelemetry;
use codex_plugin::PluginCapabilitySummary;
use codex_protocol::ThreadId;
use codex_protocol::account::PlanType;
use codex_protocol::approvals::GuardianAssessmentAction;
use codex_protocol::approvals::GuardianAssessmentDecisionSource;
use codex_protocol::approvals::GuardianAssessmentEvent;
use codex_protocol::approvals::GuardianAssessmentStatus;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::Settings;
#[cfg(target_os = "windows")]
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::plan_tool::PlanItemArg as UpdatePlanItemArg;
use codex_protocol::plan_tool::StepStatus as UpdatePlanItemStatus;
use codex_protocol::user_input::ByteRange;
use codex_protocol::user_input::TextElement;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Clear;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use ratatui::widgets::Wrap;
use tokio::sync::mpsc::UnboundedSender;
use tracing::debug;
use tracing::warn;

const DEFAULT_MODEL_DISPLAY_NAME: &str = "loading";
const TRUSTED_ACCESS_FOR_CYBER_VERIFICATION_WARNING: &str = "Your conversations have multiple flags for possible cybersecurity risk. Responses may take longer because extra safety checks are on. To get authorized for security work, join the Trusted Access for Cyber program: https://chatgpt.com/cyber";
const MEMORIES_ENABLE_NOTICE: &str = "Memories will be enabled in the next session.";
const MEMORIES_DOC_URL: &str = "https://developers.openai.com/codex/memories";
const PLAN_MODE_REASONING_SCOPE_TITLE: &str = "Apply reasoning change";
const PLAN_MODE_REASONING_SCOPE_PLAN_ONLY: &str = "Apply to Plan mode override";
const PLAN_MODE_REASONING_SCOPE_ALL_MODES: &str = "Apply to global default and Plan mode override";
const CONNECTORS_SELECTION_VIEW_ID: &str = "connectors-selection";
const PET_SELECTION_LOADING_VIEW_ID: &str = "pet-selection-loading";
const AMBIENT_PET_WRAP_GAP_COLUMNS: u16 = 2;
const TUI_STUB_MESSAGE: &str = "Not available in TUI yet.";
const PARENT_OWNED_INPUT_MESSAGE: &str =
    "This sub-agent is controlled by its parent. Direct input is disabled.";

fn normalize_thread_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

use crate::app_event::AppEvent;
use crate::app_event::ExitMode;
use crate::app_event::PermissionProfileSelection;
use crate::app_event::RateLimitRefreshOrigin;
use crate::app_event::RateLimitSource;
use crate::app_event_sender::AppEventSender;
use crate::auto_review_denials;
use crate::auto_review_denials::RecentAutoReviewDenials;
use crate::bottom_pane::ApplyPatchApprovalRequest;
use crate::bottom_pane::ApprovalRequest;
use crate::bottom_pane::BottomPane;
use crate::bottom_pane::BottomPaneParams;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::CollaborationModeIndicator;
use crate::bottom_pane::ColumnWidthMode;
use crate::bottom_pane::DOUBLE_PRESS_QUIT_SHORTCUT_ENABLED;
use crate::bottom_pane::ExecApprovalRequest;
use crate::bottom_pane::ExperimentalFeaturesView;
use crate::bottom_pane::GoalStatusIndicator;
use crate::bottom_pane::HistoryEntry;
use crate::bottom_pane::InputResult;
use crate::bottom_pane::LocalImageAttachment;
use crate::bottom_pane::McpElicitationApprovalRequest;
use crate::bottom_pane::McpServerElicitationFormRequest;
use crate::bottom_pane::MemoriesSettingsView;
use crate::bottom_pane::MentionBinding;
use crate::bottom_pane::PermissionsApprovalRequest;
use crate::bottom_pane::QUIT_SHORTCUT_TIMEOUT;
use crate::bottom_pane::QueuedInputAction;
use crate::bottom_pane::SelectionAction;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::custom_prompt_view::CustomPromptView;
use crate::bottom_pane::popup_consts::standard_popup_hint_line;
use crate::collaboration_modes;
use crate::diff_render::compact_change_label;
use crate::exec_cell::ExecCell;
use crate::exec_cell::new_active_exec_command;
use crate::exec_command::split_command_string;
use crate::exec_command::strip_bash_lc_and_escape;
use crate::history_cell;
use crate::history_cell::ActiveMcpCalls;
use crate::history_cell::HistoryCell;
use crate::history_cell::HistoryRenderMode;
use crate::history_cell::HookCell;
use crate::history_cell::McpInvocation;
use crate::history_cell::PlainHistoryCell;
use crate::history_cell::WebSearchCell;
use crate::key_hint;
use crate::key_hint::KeyBinding;
use crate::key_hint::KeyBindingListExt;
use crate::keymap::ChatKeymap;
use crate::keymap::RuntimeKeymap;
use crate::render::Insets;
use crate::render::renderable::FlexRenderable;
use crate::render::renderable::Renderable;
use crate::render::renderable::RenderableExt;
use crate::render::renderable::RenderableItem;
use crate::slash_command::SlashCommand;
use crate::status::RateLimitSnapshotDisplay;
use crate::status::remote_connection::RemoteConnectionStatus;
use crate::status_indicator_widget::STATUS_DETAILS_DEFAULT_MAX_LINES;
use crate::status_indicator_widget::StatusDetailsCapitalization;
use crate::status_indicator_widget::StatusHeader;
use crate::text_formatting::truncate_text;
use crate::tui::FrameRequester;
mod activity_groups;
mod activity_presentation;
mod cloud_plugins;
mod command_lifecycle;
mod config_panel;
mod connector_mentions;
mod connectors;
mod constructor;
mod dynamic_activity;
mod empty_state_policy;
pub(crate) use self::connectors::ConnectorScopeGeneration;
use self::connectors::ConnectorsState;
mod exec_state;
use self::exec_state::RunningCommand;
use self::exec_state::UnifiedExecProcessSummary;
use self::exec_state::UnifiedExecWaitState;
use self::exec_state::UnifiedExecWaitStreak;
use self::exec_state::command_execution_command_and_parsed;
use self::exec_state::is_standard_tool_call;
use self::exec_state::is_unified_exec_source;
mod goal_status;
use self::goal_status::GoalStatusState;
#[cfg(test)]
use self::goal_status::goal_status_indicator_from_app_goal;
mod goal_menu;
mod ide_context;
use self::ide_context::IdeContextState;
mod input_queue;
mod provider_error;
mod reconnect;
use self::input_queue::InputQueueState;
mod image_submission;
mod input_flow;
mod input_receipts;
mod input_restore;
mod input_submission;
mod interrupts;
mod questions;
mod startup_submission;
use self::interrupts::InterruptManager;
mod keymap_picker;
mod mcp_startup;
use self::mcp_startup::McpStartupStatus;
mod misalignment_policy;
pub(crate) use misalignment_policy::MisalignmentReview;
pub(crate) use misalignment_policy::MisalignmentTurnSource;
mod pets;
pub(crate) use self::pets::ConfiguredPetLoadGeneration;
mod session_flow;
mod session_header;
use self::session_header::SessionHeader;
mod clipboard;
pub(crate) use clipboard::ClipboardPasteContext;
pub(crate) use clipboard::StatusCopyFeedback;
mod copy_picker;
mod hook_lifecycle;
mod hooks;
mod interaction;
pub(crate) use interaction::KeyEventAction;
mod skills;
mod slash_command_args;
mod slash_dispatch;
mod worktree_picker;
use self::skills::collect_tool_mentions;
use self::skills::find_app_mentions;
use self::skills::find_skill_mentions_with_tool_mentions;
use self::skills::is_app_mentionable;
mod plugin_catalog;
mod plugins;
pub(crate) use self::plugins::PluginChoice;
use self::plugins::PluginInstallAuthFlowState;
use self::plugins::PluginListFetchState;
use self::plugins::PluginsCacheState;
mod plan_implementation;
use self::plan_implementation::PLAN_IMPLEMENTATION_TITLE;
mod model_command;
mod model_popup_state;
mod model_popups;
mod notifications;
pub(crate) mod quick_dials;
mod session_model_selection;
pub(crate) use self::notifications::Notification;
pub(crate) use self::session_model_selection::AstraModelPickerAction;
mod permission_discovery;
mod permission_popups;
mod permission_shortcuts;
mod permissions_menu;
pub(crate) use self::permissions_menu::auto_review_available;
pub(crate) use self::permissions_menu::cyber_model_approval_reviewer;
mod backend_banners;
mod compaction;
mod gateway_organization_notice;
mod luna_reserve_model;
mod luna_reserve_return;
mod security_setup;
pub(crate) use backend_banners::AutomaticModelSwitchReason;
mod protocol;
pub(crate) use protocol::final_agent_message;
mod protocol_requests;
mod rate_limits;
mod usage_notice;
use self::rate_limits::RateLimitErrorKind;
use self::rate_limits::RateLimitSwitchPromptState;
use self::rate_limits::RateLimitWarningState;
use self::rate_limits::app_server_rate_limit_error_kind;
pub(crate) use self::rate_limits::fallback_limit_label;
use self::rate_limits::is_app_server_cyber_policy_error;
mod recap;
mod reset_credits;
pub(crate) use self::rate_limits::limit_label_for_window;
mod completion;
mod realtime;
mod realtime_settings;
mod realtime_split_flap;
pub(crate) use realtime::MAX_REPLAY_TRANSCRIPT_CELLS;
pub(crate) use realtime::MAX_TRANSCRIPT_BYTES;
pub(crate) use realtime::RealtimeFailureCause;
pub(crate) use realtime::RealtimeTranscriptRecord;
pub(crate) use realtime::is_private_realtime_agent_item;
pub(crate) use realtime::realtime_delegation_display_text;
pub(crate) use realtime::realtime_delegation_input;
#[cfg(test)]
pub(crate) use realtime::tests::activate_voice_for_thread;
#[cfg(test)]
pub(crate) use realtime::tests::commit_realtime_history_events;
#[cfg(test)]
pub(crate) use realtime::tests::start_voice_attempt_for_test;
mod reasoning_shortcuts;
use self::realtime::RealtimeConversationUiState;
mod read_only;
mod rendering;
pub(crate) use read_only::ReadOnlyThread;
mod replay;
pub(crate) use replay::CloudReplayCorrections;
mod review;
mod review_popups;
use self::review::ReviewState;
mod safety_buffering;
mod safety_recourse;
mod service_tiers;
mod settings;
mod settings_popups;
mod side;
use self::safety_buffering::SafetyBufferingState;
mod status_state;
mod windows_sandbox_prompts;
use self::status_state::StatusIndicatorState;
use self::status_state::StatusState;
use self::status_state::TerminalTitleStatusKind;
mod status_controls;
mod status_surface_commands;
mod status_surfaces;
mod status_view;
mod statusline_reader;
pub(crate) use statusline_reader::StatuslineReadEvent;

pub(crate) mod statusline_state;
use self::status_surface_commands::StatusSurfaceOverrides;
mod streaming;
use self::status_surfaces::CachedProjectRootName;
mod thread_usage;
pub(crate) use self::thread_usage::ThreadUsageOutcome;
mod tool_lifecycle;
mod tool_requests;
mod transcript;
mod transcript_export;
mod tui_mode_picker;
mod usage_history;
use self::transcript::TranscriptState;
mod turn_lifecycle;
mod turn_runtime;
use self::turn_lifecycle::SteerHint;
use self::turn_lifecycle::TurnLifecycleState;
pub(crate) use turn_runtime::is_bio_policy_error;
mod usage;
mod user_messages;
mod working_directory;
pub(crate) use self::user_messages::MentionProjection;
use self::user_messages::MessageDelivery;
use self::user_messages::PendingSteer;
#[cfg(test)]
use self::user_messages::PendingSteerCompareKey;
use self::user_messages::QueueDrain;
use self::user_messages::QueuedUserMessage;
use self::user_messages::ShellEscapePolicy;
use self::user_messages::ThreadComposerState;
pub(crate) use self::user_messages::ThreadInputState;
pub(crate) use self::user_messages::ThreadInputStateRestoreMode;
pub(crate) use self::user_messages::UserMessage;
use self::user_messages::UserMessageDisplay;
#[cfg(test)]
use self::user_messages::UserMessageHistoryOverride;
use self::user_messages::UserMessageHistoryRecord;
use self::user_messages::UserMessageSource;
use self::user_messages::app_server_text_elements;
pub(crate) use self::user_messages::create_initial_user_message;
#[cfg(test)]
pub(crate) use self::user_messages::mention_bindings_from_user_inputs;
use self::user_messages::merge_user_messages;
use self::user_messages::merge_user_messages_with_history_record;
pub(crate) use self::user_messages::recalled_mentions;
#[cfg(test)]
use self::user_messages::remap_placeholders_for_message;
use self::user_messages::user_message_display_for_history;
use self::user_messages::user_message_for_restore;
use self::user_messages::user_message_preview_text;
pub(crate) use working_directory::background_terminal_message;
mod warnings;
#[path = "recap/mod.rs"]
pub(crate) mod year_recap;
use self::warnings::WarningDisplayState;
pub(crate) use crate::branch_summary::StatusLineGitSummary;
use crate::streaming::chunking::AdaptiveChunkingPolicy;
use crate::streaming::commit_tick::CommitTickScope;
use crate::streaming::commit_tick::run_commit_tick;
use crate::streaming::controller::PlanStreamController;
use crate::streaming::controller::StreamController;
use crate::workspace_command::WorkspaceCommandRunner;

use chrono::Local;
use codex_app_server_protocol::AskForApproval;
use codex_file_search::FileMatch;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_utils_approval_presets::ApprovalPreset;
use codex_utils_approval_presets::builtin_approval_presets;
use strum::IntoEnumIterator;
use unicode_segmentation::UnicodeSegmentation;

const USER_SHELL_COMMAND_HELP_TITLE: &str = "Prefix a command with ! to run it locally";
const USER_SHELL_COMMAND_HELP_HINT: &str = "Example: !ls";
const ASK_FOR_APPROVAL_LABEL: &str = "Ask for approval";
const APPROVE_FOR_ME_LABEL: &str = "Approve for me";
const AUTO_REVIEW_DESCRIPTION: &str = "Only ask for actions detected as potentially unsafe";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_STATUS_LINE_ITEMS: [&str; 3] = ["model-with-reasoning", "current-dir", "thread-name"];

/// Common initialization parameters shared by all `ChatWidget` constructors.
pub(crate) struct ChatWidgetInit {
    pub(crate) config: Config,
    pub(crate) local_settings: crate::local_settings::LocalSettings,
    pub(crate) frame_requester: FrameRequester,
    pub(crate) app_event_tx: AppEventSender,
    /// App-server-backed runner used by status surfaces for workspace metadata probes.
    ///
    /// Tests that do not exercise git status-line refreshes may leave this unset. Production TUI
    /// construction provides a runner for the active app-server session.
    pub(crate) workspace_command_runner: Option<WorkspaceCommandRunner>,
    pub(crate) initial_user_message: Option<UserMessage>,
    pub(crate) enhanced_keys_supported: bool,
    pub(crate) has_chatgpt_account: bool,
    pub(crate) requires_openai_auth: bool,
    pub(crate) has_codex_backend_auth: bool,
    pub(crate) model_catalog: Arc<ModelCatalog>,
    pub(crate) feedback: codex_feedback::CodexFeedback,
    pub(crate) is_first_run: bool,
    pub(crate) status_account_display: Option<StatusAccountDisplay>,
    pub(crate) initial_plan_type: Option<PlanType>,
    pub(crate) model: Option<String>,
    pub(crate) startup_tooltip_override: Option<String>,
    // Shared latch so we only warn once about invalid status-line item IDs.
    pub(crate) status_line_invalid_items_warned: Arc<AtomicBool>,
    // Shared latch so we only warn once about invalid terminal-title item IDs.
    pub(crate) terminal_title_invalid_items_warned: Arc<AtomicBool>,
    pub(crate) session_telemetry: SessionTelemetry,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExternalEditorState {
    #[default]
    Closed,
    Requested,
    Active,
}

pub(crate) type CloudIdleCheck = (
    BackendId,
    ThreadId,
    String,
    std::io::Result<tokio::sync::oneshot::Sender<()>>,
);

pub(crate) enum PendingCloudStatus {
    AwaitingTurn,
    /// An automatic history read failed. A manual reopen may need to check for a missed completion.
    RecoveryFailed,
    CheckingIdle(String, tokio_util::task::AbortOnDropHandle<CloudIdleCheck>),
}

/// Maintains the per-session UI state and interaction state machines for the chat screen.
///
/// `ChatWidget` owns the state derived from the protocol event stream (history cells, streaming
/// buffers, bottom-pane overlays, and transient status text) and turns key presses into user
/// intent (`Op` submissions and `AppEvent` requests).
///
/// It is not responsible for running the agent itself; it reflects progress by updating UI state
/// and by sending requests back to codex-core.
///
/// Quit/interrupt behavior intentionally spans layers: the bottom pane owns local input routing
/// (which view gets Ctrl+C), while `ChatWidget` owns process-level decisions such as interrupting
/// active work, arming the double-press quit shortcut, and requesting shutdown-first exit.
pub(crate) struct ChatWidget {
    pub(crate) bidi_layout: bool,
    pub(crate) model_welcome: Option<crate::app::ModelWelcome>,
    pub(crate) empty_state_animation:
        std::cell::RefCell<crate::empty_state_animation::EmptyStateAnimation>,
    /// Saved thread preference. The selected model can require or temporarily pause Daybreak.
    pub(crate) daybreak_enabled: bool,
    app_event_tx: AppEventSender,
    codex_op_target: CodexOpTarget,
    bottom_pane: BottomPane,
    transcript: TranscriptState,
    pub(crate) needs_config_rebuild: bool,
    config: Config,
    pub(crate) local_settings: crate::local_settings::LocalSettings,
    pub(crate) config_panel_tui: codex_config::types::Tui,
    pub(crate) config_panel_reasoning_summary: Option<(BackendId, Option<ReasoningSummary>)>,
    raw_output_mode: bool,
    /// Runtime value resolved by core. `config.service_tier` remains the explicit user choice.
    effective_service_tier: Option<String>,
    /// The unmasked collaboration mode settings (always Default mode).
    ///
    /// Masks are applied on top of this base mode to derive the effective mode.
    current_collaboration_mode: CollaborationMode,
    /// The currently active collaboration mask, if any.
    active_collaboration_mask: Option<CollaborationModeMask>,
    /// Chat-local return choices for the independent Plan and Default effort selectors.
    effort_before_persistent: HashMap<ModeKind, ReasoningEffortConfig>,
    has_chatgpt_account: bool,
    pub(crate) requires_openai_auth: bool,
    has_codex_backend_auth: bool,
    model_catalog: Arc<ModelCatalog>,
    model_popup_request_id: Option<uuid::Uuid>,
    /// The inherited or invalidated catalog needs a forwarding check before starting a turn.
    pub(crate) daybreak_refresh_pending: bool,
    /// Cloud settings accepted for future turns. Serving model metadata comes from the session.
    pub(crate) cloud_picker_selection:
        Option<crate::app_server_session::user_message_submission::CloudModelSelection>,
    pub(crate) pending_cloud_turn_settings:
        Option<crate::app_server_session::user_message_submission::PendingCloudTurnSettings>,
    /// An app event has been queued to open the permissions picker, but no view exists yet.
    pub(crate) permission_popup_pending: bool,
    permission_popup_request_id: Option<uuid::Uuid>,
    permission_discovery: Option<crate::permission_discovery::PermissionDiscovery>,
    inline_permission_profile_selection:
        Option<permission_discovery::InlinePermissionProfileSelection>,
    worktree_popup_request_id: Option<uuid::Uuid>,
    permission_profiles_menu_opened: bool,
    model_popup_model_ids: Vec<String>,
    session_telemetry: SessionTelemetry,
    session_header: SessionHeader,
    pub(crate) initial_user_message: Option<UserMessage>,
    status_account_display: Option<StatusAccountDisplay>,
    pub(crate) remote_connection: Option<RemoteConnectionStatus>,
    pub(crate) app_server_path_convention: Option<PathConvention>,
    pub(crate) statusline_feature_enabled: bool,
    /// The startup choice stays fixed, but the active server can forbid provider reads.
    pub(crate) statusline_blocked_by_policy: bool,
    statusline_read: Option<statusline_reader::ActiveStatuslineRead>,
    pub(crate) statusline_disconnected: bool,
    /// Remote app servers cannot read image paths on the TUI host.
    pub(crate) snapshot_local_images: bool,
    pub(crate) thread_params_mode: crate::app_server_session::ThreadParamsMode,
    pending_image_submission: Option<image_submission::PendingImageSubmission>,
    pub(crate) local_worktree_operations: bool,
    pub(crate) windows_sandbox_local_server: bool,
    pub(crate) windows_sandbox_config: crate::windows_sandbox::WindowsSandboxConfig,
    pub(crate) windows_sandbox_host: crate::app::WindowsSandboxHost,
    #[cfg(any(target_os = "windows", test))]
    pub(crate) windows_sandbox_elevated_setup_complete: bool,
    token_info: Option<TokenUsageInfo>,
    token_usage_pending: bool,
    // ChatGPT limits are shared across chats. Gateway spend belongs to this widget's thread.
    rate_limit_snapshots_by_limit_id: BTreeMap<String, RateLimitSnapshotDisplay>,
    pub(crate) provider_usage_unavailable_for: Option<ThreadId>,
    inherited_quota_provider: Option<String>,
    // Only StatusView owns a report. Finishing a read after dismissal can still update the cache.
    active_status: std::sync::Weak<StatusReport>,
    pending_status_quota: HashMap<uuid::Uuid, std::sync::Weak<StatusReport>>,
    pending_rate_limit_reset_request_id: Option<u64>,
    pending_rate_limit_reset_idempotency_key: Option<String>,
    rate_limit_reset_picker_request_id: Option<u64>,
    pending_rate_limit_reset_hint_request_id: Option<u64>,
    pending_usage_menu_rate_limit_request_id: Option<u64>,
    pending_rate_limit_reset_hint: Option<PlainHistoryCell>,
    available_rate_limit_reset_credits: Option<i64>,
    next_rate_limit_reset_request_id: u64,
    pub(crate) account_plan: Option<PlanType>,
    quota_plan: Option<PlanType>,
    plan_type: Option<PlanType>,
    codex_rate_limit_reached_type: Option<RateLimitReachedType>,
    codex_spend_control_reached: Option<bool>,
    rate_limit_warnings: RateLimitWarningState,
    clock_format: crate::clock_format::ClockFormat,
    usage_notice_state: usage_notice::UsageNoticeState,
    backend_banner_state: backend_banners::BackendBannerState,
    pub(crate) security_setup_request_id: uuid::Uuid,
    security_setup_presented: bool,
    security_setup_identity: Option<crate::security_setup::Identity>,
    security_setup_dismissed: bool,
    year_recap: Option<year_recap::State>,
    automatic_model_switch_state: backend_banners::AutomaticModelSwitchState,
    backend_banner_notice_model: Option<String>,
    // Remember the account's Reserve entry notice across chats and transient banner refreshes.
    luna_reserve_notice_account_id: Option<String>,
    pub(crate) warning_display_state: WarningDisplayState,
    pub(crate) composer_images: Option<crate::transcript_image::composer::ComposerImages>,
    pub(crate) rendered_selection: std::cell::RefCell<crate::rendered_selection::RenderedSelection>,
    rate_limit_switch_prompt: RateLimitSwitchPromptState,
    add_credits_nudge_email_in_flight: Option<rate_limits::PendingCreditsNudge>,
    adaptive_chunking: AdaptiveChunkingPolicy,
    // Stream lifecycle controller
    stream_controller: Option<StreamController>,
    // Stream lifecycle controller for proposed plan output.
    plan_stream_controller: Option<PlanStreamController>,
    pending_stream_consolidations: usize,
    /// Copy feedback is discarded with its originating conversation.
    pending_clipboard: Option<clipboard::PendingCopy>,
    pending_image_paste: Option<clipboard::PendingImagePaste>,
    /// Legacy terminals report auto-repeat as new presses; suppress the burst after a slow paste.
    suppress_image_paste_until: Instant,
    copy_last_response_binding: Vec<KeyBinding>,
    running_commands: HashMap<String, RunningCommand>,
    pub(crate) collab_agent_metadata: Arc<HashMap<ThreadId, AgentMetadata>>,
    pending_collab_spawn_requests: HashMap<String, multi_agents::SpawnRequestSummary>,
    suppressed_exec_calls: HashSet<String>,
    skills_all: Vec<SkillMetadata>,
    skills_initial_state: Option<HashMap<PathUri, bool>>,
    last_unified_wait: Option<UnifiedExecWaitState>,
    unified_exec_wait_streak: Option<UnifiedExecWaitStreak>,
    turn_lifecycle: TurnLifecycleState,
    safety_recourse: Option<safety_recourse::PendingRecourse>,
    /// A verified fork's follow-up must be submitted directly, before ordinary queued input.
    pub(crate) pending_safety_rewrite: Option<(ThreadId, String)>,
    realtime_conversation: RealtimeConversationUiState,
    realtime_conversation_available_for_thread: bool,
    safety_buffering: SafetyBufferingState,
    task_complete_pending: bool,
    unified_exec_processes: Vec<UnifiedExecProcessSummary>,
    /// Exits observed during the pending list request take precedence over its response.
    pending_terminal_restore: Option<(uuid::Uuid, HashSet<String>)>,
    /// Latest status per (server name, environment ID) in the active startup round. Its presence keeps
    /// the composer busy, and its terminal outcomes determine the round's summary.
    mcp_startup_status: Option<HashMap<(String, Option<String>), McpStartupStatus>>,
    /// Last diagnostic per server, so replayed terminal updates are only reported once.
    mcp_startup_last_diagnostics: HashMap<(String, Option<String>), McpStartupStatus>,
    connectors: ConnectorsState,
    ide_context: IdeContextState,
    /// Plugin requests share the account boundary across thread binding and cwd changes.
    pub(crate) plugin_account_generation: ConnectorScopeGeneration,
    /// Overlapping catalog requests from other resident editors have independent lifetimes.
    pub(crate) pending_plugin_mentions_refresh: Option<uuid::Uuid>,
    plugins_cache: PluginsCacheState,
    plugins_fetch_state: PluginListFetchState,
    pending_plugin_choices: Vec<std::sync::Weak<PluginChoice>>,
    plugin_remote_sections_loading: bool,
    plugin_remote_sections_loaded: bool,
    plugin_remote_section_errors: Vec<crate::app_event::PluginRemoteSectionError>,
    plugin_install_apps_needing_auth: Vec<AppSummary>,
    plugin_install_auth_flow: Option<PluginInstallAuthFlowState>,
    plugins_active_tab_id: Option<String>,
    newly_installed_marketplace_tab_id: Option<String>,
    // Queue of interruptive UI events deferred during an active write cycle
    interrupts: InterruptManager,
    // Accumulates the current reasoning block text to extract a header
    reasoning_buffer: String,
    // Keep the last usable heading through tools and empty reasoning items.
    reasoning_header: Option<StatusHeader>,
    // Preserves reasoning-summary part boundaries for transcript-only recording.
    reasoning_summary_parts: Vec<String>,
    status_state: StatusState,
    review: ReviewState,
    // Active hook runs render in a dedicated live cell so they can run alongside tools.
    active_hook_cell: Option<HookCell>,
    // Reused for built-in pet CDN requests so redirects remain route-aware.
    pub(crate) pet_http_client: codex_http_client::RouteAwareClientPool,
    // Ambient companion rendered over the transcript area, never inside the footer rows.
    ambient_pet: Option<crate::pets::AmbientPet>,
    configured_pet_load_generation: Option<ConfiguredPetLoadGeneration>,
    pet_picker_preview_state: crate::pets::PetPickerPreviewState,
    pet_picker_preview_pet: Option<crate::pets::AmbientPet>,
    pet_picker_preview_request_id: Option<u64>,
    pet_picker_preview_image_visible: std::cell::Cell<bool>,
    pet_selection_load_request_id: Option<u64>,
    #[cfg(test)]
    pet_image_support_override: Option<crate::pets::PetImageSupport>,
    thread_id: Option<ThreadId>,
    /// Selected Cloud thread before its first session arrives. Keep the configured ID
    /// empty so startup and queued input continue to wait for server settings.
    pending_cloud_thread: Option<ThreadId>,
    pub(crate) cloud_task_login: std::sync::Weak<()>,
    thread_name: Option<String>,
    thread_rename_block_message: Option<String>,
    active_side_conversation: bool,
    pub(crate) opening_dot: Option<crate::dot::Opening>,
    pub(crate) dot_room: Option<String>,
    dot_typing: Option<crate::dot::cell::TypingIndicator>,
    pub(crate) dot_retry_draft: Option<crate::dot::RetryDraft>,
    pub(crate) dot_reply: Option<crate::dot::transport::ReplyTo>,
    blocks_direct_input: bool,
    read_only_thread: Option<ReadOnlyThread>,
    pub(crate) read_only_history: bool,
    thread_settings_confirmed: bool,
    pub(crate) confirmed_permissions: Option<Arc<crate::session_state::ConfirmedPermissions>>,
    provider_error: Option<codex_app_server_protocol::ModelProviderError>,
    /// Covers both queued and executing forks so repeated shortcuts cannot queue another one.
    pub(crate) fork_in_progress: bool,
    misalignment_policy_violation: Option<misalignment_policy::MisalignmentViolation>,
    normal_placeholder_text: String,
    side_placeholder_text: String,
    forked_from: Option<ThreadId>,
    interrupted_turn_notice_mode: InterruptedTurnNoticeMode,
    frame_requester: FrameRequester,
    // Whether to include the initial welcome banner on session configured
    show_welcome_banner: bool,
    // One-shot tooltip override for the primary startup session.
    startup_tooltip_override: Option<String>,
    // When resuming an existing session (selected via resume picker), avoid an
    // immediate redraw on SessionConfigured to prevent a gratuitous UI flicker.
    suppress_session_configured_redraw: bool,
    // During snapshot restore, defer startup prompt submission until replayed
    // history has been rendered so resumed/forked prompts keep chronological
    // order.
    suppress_initial_user_message_submit: bool,
    input_queue: InputQueueState,
    /// Hold this conversation's queued input until its reply stream is usable.
    pub(crate) thread_stream_disconnected: bool,
    /// A turn-less Cloud status awaiting lifecycle evidence for this widget.
    pub(crate) pending_cloud_status: Option<PendingCloudStatus>,
    /// Intercepted live completion ID and its preview once history has been reconciled.
    pub(crate) intercepted_cloud_completion: Option<(String, Option<String>)>,
    safety_buffering_prompt: Option<UserMessage>,
    safety_buffering_source: UserMessageSource,
    /// Main chat-surface bindings resolved from `tui.keymap.chat`.
    chat_keymap: ChatKeymap,
    /// Whether a second host is listening, independent of whether the current draft can switch.
    pub(crate) has_alternate_backend: bool,
    pub(crate) has_local_app_server: bool,
    new_backend_label: Option<String>,
    cloud_environment_name: Option<String>,
    /// Whether the preset submenu owns the next key.
    quick_dial_menu: bool,
    /// Ignore a held key after it dismisses the preset submenu.
    quick_dial_menu_key_guard: Option<crate::activation_key_guard::ActivationKeyGuard>,
    permission_shortcut_pending: bool,
    // Pending notification to show when unfocused on next Draw
    pub(crate) pending_notification: Option<Notification>,
    /// When `Some`, the user has pressed a quit shortcut and the second press
    /// must occur before `quit_shortcut_expires_at`.
    quit_shortcut_expires_at: Option<Instant>,
    /// Tracks which quit shortcut key was pressed first.
    ///
    /// We require the second press to match this key so `Ctrl+C` followed by
    /// `Ctrl+D` (or vice versa) doesn't quit accidentally.
    quit_shortcut_key: Option<KeyBinding>,
    // Runtime metrics accumulated across delta snapshots for the active turn.
    turn_runtime_metrics: RuntimeMetricsSummary,
    last_rendered_width: std::cell::Cell<Option<u16>>,
    // Feedback sink for /feedback
    feedback: codex_feedback::CodexFeedback,
    // Current session rollout path (if known)
    current_rollout_path: Option<PathBuf>,
    // Working directory of the displayed session.
    current_cwd: PathUri,
    current_workspace_roots: Vec<PathUri>,
    default_environment_cwd: Option<crate::session_state::EnvironmentCwd>,
    // App-server-backed command runner for status-line workspace metadata lookups.
    workspace_command_runner: Option<WorkspaceCommandRunner>,
    // Instruction source files loaded for the current session, supplied by app-server.
    instruction_source_paths: Vec<PathUri>,
    // Runtime network proxy bind addresses from SessionConfigured.
    session_network_proxy: Option<SessionNetworkProxyRuntime>,
    // Shared latch so we only warn once about invalid status-line item IDs.
    status_line_invalid_items_warned: Arc<AtomicBool>,
    // Shared latch so we only warn once about invalid terminal-title item IDs.
    terminal_title_invalid_items_warned: Arc<AtomicBool>,
    // Last terminal title emitted, to avoid writing duplicate OSC updates.
    pub(crate) last_terminal_title: Option<String>,
    // Last visible "action required" state observed by the terminal-title renderer.
    last_terminal_title_requires_action: bool,
    // Original terminal-title config captured when the setup UI opens.
    //
    // The outer `Option` tracks whether a setup session is active (`Some`)
    // or not (`None`). The inner `Option<Vec<String>>` mirrors the shape
    // of `config.tui_terminal_title` (which is `None` when using defaults).
    // On cancel or persist-failure the inner value is restored to config;
    // on confirm the outer is set to `None` to end the session.
    terminal_title_setup_original_items: Option<Option<Vec<String>>>,
    // Explicit per-thread layout choices made through `/title` and `/statusline`.
    status_surface_overrides: StatusSurfaceOverrides,
    // Baseline instant used to animate spinner-prefixed title statuses.
    terminal_title_animation_origin: Instant,
    // The foreground loop refreshes the title at this deadline without drawing a frame.
    pub(crate) terminal_title_next_refresh: Option<Instant>,
    // Cached project-root display name keyed by cwd for status/title rendering.
    status_line_project_root_name_cache: Option<CachedProjectRootName>,
    // Cached git branch name for the status line (None if unknown).
    status_line_branch: Option<String>,
    // CWD used to resolve the cached branch; change resets branch state.
    status_line_branch_cwd: Option<PathBuf>,
    // True while an async branch lookup is in flight.
    status_line_branch_pending: bool,
    // True once we've attempted a branch lookup for the current CWD.
    status_line_branch_lookup_complete: bool,
    // Cached PR and branch-change summary for the active status-line cwd.
    status_line_git_summary: Option<StatusLineGitSummary>,
    status_line_git_summary_context: Option<(
        PathBuf,
        Option<ThreadId>,
        crate::branch_summary::PullRequestLookup,
    )>,
    status_line_git_summary_pending: Option<tokio_util::task::AbortOnDropHandle<()>>,
    // True once we've attempted a Git summary lookup for the current CWD.
    status_line_git_summary_lookup_complete: bool,
    // Cached workspace notification headline for the status line.
    status_line_workspace_headline: Option<String>,
    // Request ID for the async workspace headline fetch currently in flight.
    status_line_workspace_headline_pending_request_id: Option<uuid::Uuid>,
    // Last time a workspace headline fetch was requested.
    status_line_workspace_headline_last_requested_at: Option<Instant>,
    // Set after the backend reports the workspace-message feature gate is disabled.
    status_line_workspace_messages_disabled: bool,
    // Cached backend-estimated cost and bounded refresh state for the current thread.
    thread_usage: thread_usage::ThreadUsageState,
    // Current thread-goal status shown in the status line when plan mode is inactive.
    current_goal_status_indicator: Option<GoalStatusIndicator>,
    current_goal_status: Option<GoalStatusState>,
    external_editor_state: ExternalEditorState,
    last_rendered_user_message_display: Option<UserMessageDisplay>,
    last_rendered_user_message_client_id: Option<String>,
    last_non_retry_error: Option<(String, String)>,
    // Keep fixture storage alive until all other widget fields have been dropped.
    #[cfg(test)]
    pub(crate) test_codex_home: Option<tempfile::TempDir>,
}

#[cfg_attr(not(test), allow(dead_code))]
enum CodexOpTarget {
    Direct(UnboundedSender<AppCommand>),
    AppEvent,
}

/// Snapshot of active-cell state that affects transcript overlay rendering.
///
/// The overlay keeps a cached "live tail" for the in-flight cell; this key lets
/// it cheaply decide when to recompute that tail as the active cell evolves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActiveCellTranscriptKey {
    /// Whether unchanged keys may reuse the live layout across redraws.
    /// External state can change a cell without advancing the widget's revision.
    pub(crate) cacheable: bool,
    /// Cache-busting revision for in-place updates.
    ///
    /// Many active cells are updated incrementally while streaming (for example when exec groups
    /// add output or change status), and the transcript overlay caches its live tail, so this
    /// revision gives a cheap way to say "same active cell, but its transcript output is different
    /// now". Callers bump it on any mutation that can affect `HistoryCell::transcript_lines`.
    pub(crate) revision: u64,
    /// Whether the active cell continues the prior stream, which affects
    /// spacing between transcript blocks.
    pub(crate) is_stream_continuation: bool,
    /// Optional animation tick for time-dependent transcript output.
    ///
    /// When this changes, the overlay recomputes the cached tail even if the revision and width
    /// are unchanged, which is how shimmer/spinner visuals can animate in the overlay without any
    /// underlying data change.
    pub(crate) animation_tick: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum InterruptedTurnNoticeMode {
    #[default]
    Default,
    Suppress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReplayKind {
    ResumeInitialMessages,
    ThreadSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionConfiguredDisplay {
    Normal,
    /// Apply session state without emitting the session info cell.
    Quiet,
    SideConversation,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum TurnAbortReason {
    Interrupted,
    BudgetLimited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThreadItemRenderSource {
    Live,
    Replay(ReplayKind),
}

impl ThreadItemRenderSource {
    fn is_replay(self) -> bool {
        matches!(self, Self::Replay(_))
    }

    fn replay_kind(self) -> Option<ReplayKind> {
        match self {
            Self::Live => None,
            Self::Replay(replay_kind) => Some(replay_kind),
        }
    }
}

fn exec_approval_request_from_params(
    params: CommandExecutionRequestApprovalParams,
    fallback_cwd: &AbsolutePathBuf,
) -> ExecApprovalRequestEvent {
    // TODO(anp): Keep this as PathUri once `tui::approval_events::ExecApprovalRequestEvent` and
    // approval rendering support foreign paths.
    let cwd = params
        .cwd
        .and_then(|cwd| cwd.to_inferred_abs_path())
        .unwrap_or_else(|| fallback_cwd.clone());
    ExecApprovalRequestEvent {
        kind: params.kind,
        call_id: params.item_id,
        command: params
            .command
            .as_deref()
            .map(split_command_string)
            .unwrap_or_default(),
        cwd,
        reason: params.reason,
        network_approval_context: params.network_approval_context,
        additional_permissions: params.additional_permissions,
        turn_id: params.turn_id,
        approval_id: params.approval_id,
        environment_id: params.environment_id,
        proposed_execpolicy_amendment: params.proposed_execpolicy_amendment,
        proposed_network_policy_amendments: params.proposed_network_policy_amendments,
        available_decisions: params.available_decisions,
    }
}

fn patch_approval_request_from_params(
    params: FileChangeRequestApprovalParams,
) -> ApplyPatchApprovalRequestEvent {
    ApplyPatchApprovalRequestEvent {
        call_id: params.item_id,
        turn_id: params.turn_id,
        changes: Vec::new(),
        reason: params.reason,
        grant_root: params.grant_root,
    }
}

fn token_usage_info_from_app_server(token_usage: ThreadTokenUsage) -> TokenUsageInfo {
    TokenUsageInfo {
        total_token_usage: token_usage.total.into(),
        last_token_usage: token_usage.last.into(),
        model_context_window: token_usage.model_context_window,
    }
}

impl ChatWidget {
    /// Stores or overwrites the cached nickname and role for a collab agent thread.
    ///
    /// Called by `App::upsert_agent_picker_thread` and `App::replace_chat_widget` to keep the
    /// rendering metadata in sync with the navigation cache. Must be called before any
    /// notification referencing this thread is processed, otherwise the rendered item will fall
    /// back to showing the raw thread id.
    pub(crate) fn set_collab_agent_metadata(
        &mut self,
        thread_id: ThreadId,
        agent_nickname: Option<String>,
        agent_role: Option<String>,
    ) {
        let metadata = AgentMetadata {
            agent_nickname,
            agent_role,
        };
        if self.collab_agent_metadata.get(&thread_id) != Some(&metadata) {
            Arc::make_mut(&mut self.collab_agent_metadata).insert(thread_id, metadata);
        }
    }

    /// Returns the cached metadata for a thread, defaulting to empty if none has been registered.
    pub(crate) fn collab_agent_metadata(&self, thread_id: ThreadId) -> AgentMetadata {
        self.collab_agent_metadata
            .get(&thread_id)
            .cloned()
            .unwrap_or_default()
    }

    fn restore_retry_status_header_if_present(&mut self) {
        if let Some(header) = self.status_state.take_retry_status_header() {
            self.set_status_header(header);
        }
    }

    pub(crate) fn open_feedback(
        &mut self,
        mode: crate::ThreadParamsMode,
        share: Option<crate::app_event::FeedbackShareTarget>,
    ) {
        use crate::ThreadParamsMode;
        let unavailable = match mode {
            ThreadParamsMode::Remote | ThreadParamsMode::Cloud if !self.config.feedback_enabled => {
                "Feedback uploads are disabled, and saving a ZIP requires a local app server."
            }
            ThreadParamsMode::Cloud if self.thread_id.is_none() => {
                "Open a Cloud thread to send feedback."
            }
            _ => {
                return self
                    .show_selection_view(crate::bottom_pane::feedback_selection_params(share));
            }
        };
        self.add_info_message(unavailable.to_string(), /*hint*/ None);
    }

    pub(crate) fn open_feedback_note(
        &mut self,
        category: crate::app_event::FeedbackCategory,
        consent: crate::app_event::FeedbackConsent,
        share: Option<crate::app_event::FeedbackShareTarget>,
        feedback_audience: crate::bottom_pane::FeedbackAudience,
        can_save: bool,
    ) {
        let mut view = crate::bottom_pane::FeedbackNoteView::new(
            category,
            self.turn_lifecycle.last_turn_id.clone(),
            self.app_event_tx.clone(),
            consent,
            self.config.feedback_enabled.then_some(feedback_audience),
            can_save,
        );
        view.share = share;
        self.bottom_pane.show_view(Box::new(view));
        self.request_redraw();
    }

    pub(crate) fn open_app_link_view(&mut self, params: crate::bottom_pane::AppLinkViewParams) {
        let view = crate::bottom_pane::AppLinkView::new_with_keymap(
            params,
            self.app_event_tx.clone(),
            self.bottom_pane.list_keymap(),
        );
        self.bottom_pane.show_view(Box::new(view));
        self.request_redraw();
    }

    pub(crate) fn dismiss_app_server_request(&mut self, request: &ResolvedAppServerRequest) {
        // A remotely resolved request must not remain user-actionable. It may be
        // materialized in the bottom pane or still deferred behind active streaming.
        let request_thread_id = match request {
            ResolvedAppServerRequest::ExecApproval { thread_id, .. }
            | ResolvedAppServerRequest::FileChangeApproval { thread_id, .. }
            | ResolvedAppServerRequest::AppSignIn { thread_id, .. }
            | ResolvedAppServerRequest::PermissionsApproval { thread_id, .. } => {
                Some(thread_id.as_str())
            }
            ResolvedAppServerRequest::UserInput { .. }
            | ResolvedAppServerRequest::McpElicitation { .. } => None,
        };
        let removed_deferred = request_thread_id.is_none_or(|request_thread_id| {
            self.thread_id
                .is_some_and(|thread_id| thread_id.to_string() == request_thread_id)
        }) && self.interrupts.remove_resolved_prompt(request);
        let had_modal_or_popup = !self.bottom_pane.no_modal_or_popup_active();
        let removed_visible = self.bottom_pane.dismiss_app_server_request(request);
        if removed_visible && had_modal_or_popup && self.bottom_pane.no_modal_or_popup_active() {
            self.on_modal_or_popup_closed();
        }
        if removed_deferred || removed_visible {
            self.request_redraw();
        }
    }

    pub(crate) fn open_feedback_consent(
        &mut self,
        share: Option<crate::app_event::FeedbackShareTarget>,
        category: crate::app_event::FeedbackCategory,
        mode: crate::ThreadParamsMode,
    ) {
        if mode == crate::ThreadParamsMode::Cloud {
            if let Some(id) = self.thread_id
                && self.config.feedback_enabled
            {
                let view = crate::bottom_pane::CloudFeedbackConsentView::new(
                    category,
                    id,
                    self.app_event_tx.clone(),
                    self.bottom_pane.list_keymap(),
                );
                self.show_bottom_pane_view(Box::new(view));
            } else {
                self.open_feedback(mode, /*share*/ None);
            }
            return;
        }
        let snapshot = self.feedback.snapshot(self.thread_id);
        #[cfg(target_os = "windows")]
        let include_windows_sandbox_log =
            codex_windows_sandbox::current_log_file_path_for_codex_home(
                &self.local_settings.codex_home,
            )
            .is_file();
        #[cfg(not(target_os = "windows"))]
        let include_windows_sandbox_log = false;
        let params = crate::bottom_pane::feedback_consent_params(
            share,
            category,
            self.current_rollout_path.clone(),
            self.thread_id
                .map(|thread_id| format!("auto-review-rollout-{thread_id}.jsonl")),
            include_windows_sandbox_log,
            mode == crate::ThreadParamsMode::Embedded,
            snapshot.feedback_diagnostics(),
        );
        self.bottom_pane.show_selection_view(params);
        self.request_redraw();
    }

    pub(crate) fn open_feature_enable_prompt(&mut self, feature: Feature) {
        let (label, name) = match feature {
            Feature::Collab => ("Subagents", "subagents"),
            Feature::MemoryTool => ("Memories", "memories"),
            _ => return,
        };
        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some(format!("Enable {name}?")),
            subtitle: Some(format!("{label} are disabled in this TUI session.")),
            footer_note: (feature == Feature::MemoryTool).then(|| {
                Line::from(vec![
                    "Learn more: ".dim(),
                    MEMORIES_DOC_URL.cyan().underlined(),
                ])
            }),
            footer_hint: Some(standard_popup_hint_line()),
            items: vec![
                SelectionItem {
                    name: "Yes, enable".to_string(),
                    description: Some(
                        "Save on the server for new threads without changing this thread"
                            .to_string(),
                    ),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::EnableFeatureForNewThreads(feature));
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Not now".to_string(),
                    description: Some(format!("Keep {name} disabled")),
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
    }

    pub(crate) fn open_memories_popup(&mut self) {
        if !self.config.features.enabled(Feature::MemoryTool) {
            self.open_feature_enable_prompt(Feature::MemoryTool);
            return;
        }

        let view = MemoriesSettingsView::new(
            self.config.memories.use_memories,
            self.config.memories.generate_memories,
            self.app_event_tx.clone(),
            self.bottom_pane.list_keymap(),
        );
        self.bottom_pane.show_view(Box::new(view));
    }

    pub(crate) fn set_memory_settings(&mut self, use_memories: bool, generate_memories: bool) {
        self.config.memories.use_memories = use_memories;
        self.config.memories.generate_memories = generate_memories;
    }

    fn sync_context_window_visibility(&mut self) {
        let hidden = self.read_only_history || self.token_usage_pending;
        let hidden = hidden || self.dot_room.is_some();
        self.bottom_pane.set_context_window_hidden(hidden);
    }

    pub(crate) fn set_token_info(&mut self, info: Option<TokenUsageInfo>) {
        match info {
            Some(info) => self.apply_token_info(info),
            None => {
                self.token_usage_pending = true;
                self.sync_context_window_visibility();
                self.bottom_pane
                    .set_context_window(/*percent*/ None, /*used_tokens*/ None);
                self.token_info = None;
            }
        }
    }

    fn apply_token_info(&mut self, info: TokenUsageInfo) {
        self.token_usage_pending = false;
        self.sync_context_window_visibility();
        let percent = self.context_remaining_percent(&info);
        let used_tokens = self.context_used_tokens(&info, percent.is_some());
        self.bottom_pane.set_context_window(percent, used_tokens);
        self.token_info = Some(info);
    }

    fn context_remaining_percent(&self, info: &TokenUsageInfo) -> Option<i64> {
        info.model_context_window.map(|window| {
            info.last_token_usage
                .percent_of_context_window_remaining(window)
        })
    }

    fn context_used_tokens(&self, info: &TokenUsageInfo, percent_known: bool) -> Option<i64> {
        if percent_known {
            return None;
        }

        Some(info.total_token_usage.tokens_in_context_window())
    }

    fn reset_review_mode(&mut self) {
        self.review.is_review_mode = false;
        if let Some(saved) = self.review.pre_review_token_info.take() {
            match saved {
                Some(info) => self.apply_token_info(info),
                None => {
                    self.bottom_pane
                        .set_context_window(/*percent*/ None, /*used_tokens*/ None);
                    self.token_info = None;
                }
            }
        }
    }

    pub(crate) fn handle_history_entry_response(&mut self, event: HistoryLookupResponse) {
        self.bottom_pane.on_history_lookup_response(event);
    }

    pub(crate) fn pre_draw_tick(&mut self) {
        self.update_due_hook_visibility();
        self.schedule_hook_timer_if_needed();
        self.tick_rate_limit_recovery_prompt(Instant::now());
        self.bottom_pane.pre_draw_tick();
        // A settings save can close its picker between keypresses.
        if self.input_queue.wait_for_picker && !self.has_active_modal() {
            self.maybe_send_next_queued_input();
        }
        self.flush_realtime_transcript_history();
        self.refresh_realtime_microphone_level();
        self.tick_ambient_pet();
        self.refresh_goal_status_indicator_for_time_tick();
        if self.terminal_title_shows_action_required() != self.last_terminal_title_requires_action {
            self.refresh_terminal_title();
        }
        if self.should_animate_terminal_title_spinner()
            || self.should_animate_terminal_title_action_required()
        {
            self.refresh_terminal_title();
        }
        self.refresh_status_line_if_workspace_headline_due();
        self.refresh_thread_usage_if_settlement_due();
        self.refresh_terminal_program_status();
    }

    pub(crate) fn refresh_terminal_program_status(&self) {
        let status = self.desired_program_status();
        if let Err(err) = crate::terminal_program_status::set_terminal_program_status(
            status,
            self.session_status_detail(status),
        ) {
            tracing::debug!(error = %err, "failed to set terminal program status");
        }
    }

    fn flush_active_cell(&mut self) {
        if let Some(active) = self.transcript.take_active_cell() {
            self.app_event_tx.send(AppEvent::InsertHistoryCell(active));
            self.request_pending_usage_output_insertion();
        }
    }

    fn has_completed_tool_activity(&self) -> bool {
        self.transcript.active_cell.as_ref().is_some_and(|cell| {
            cell.as_any()
                .downcast_ref::<ExecCell>()
                .is_some_and(|cell| !cell.is_active())
                || (cell.as_any().is::<ActiveMcpCalls>() && !cell.is_pending_tool())
                || cell
                    .as_any()
                    .downcast_ref::<history_cell::ComputerActivityCell>()
                    .is_some_and(|cell| !cell.is_active())
        })
    }

    fn flush_completed_tool_activity(&mut self) {
        if self.has_completed_tool_activity() {
            self.flush_active_cell();
        }
    }

    pub(crate) fn add_to_history(&mut self, cell: impl HistoryCell + 'static) {
        self.add_boxed_history(Box::new(cell));
    }

    fn add_boxed_history(&mut self, cell: Box<dyn HistoryCell>) {
        let Err(cell) = self.absorb_activity_detail(cell) else {
            return;
        };
        if let Some(active) = self.take_history_insertion_prefix(cell.as_ref()) {
            self.app_event_tx.send(AppEvent::InsertHistoryCell(active));
            self.request_pending_usage_output_insertion();
        }
        let event = match &self.transcript.recovery_order {
            Some(order) if order.position(cell.as_ref()).is_some() => {
                AppEvent::InsertRecoveredHistoryCell {
                    cell,
                    order: Arc::clone(order),
                }
            }
            _ => AppEvent::InsertHistoryCell(cell),
        };
        self.app_event_tx.send(event);
    }

    fn take_history_insertion_prefix(
        &mut self,
        cell: &dyn HistoryCell,
    ) -> Option<Box<dyn HistoryCell>> {
        let active = self.transcript.active_cell.as_ref()?;
        // Keep the placeholder session header as the active cell until real session info arrives,
        // so we can merge headers instead of committing a duplicate box to history.
        if !self.is_session_configured()
            && active
                .as_any()
                .is::<history_cell::SessionHeaderHistoryCell>()
        {
            return None;
        }
        let history_width = self
            .last_rendered_width
            .get()
            .map(|width| self.history_wrap_width(width))
            .unwrap_or(u16::MAX);

        // Patches always have a header. Checking visibility by rendering would build the full diff.
        if cell.as_any().is::<history_cell::PatchHistoryCell>()
            || !cell
                .display_lines_for_mode(history_width, self.history_render_mode())
                .is_empty()
        {
            // Only break exec grouping if the cell renders visible lines.
            if !self.has_active_stream_tail() {
                return self.transcript.take_active_cell();
            }
        } else if self.has_completed_tool_activity()
            && !cell.transcript_lines(history_width).is_empty()
        {
            return self.transcript.take_active_cell();
        }
        None
    }

    fn enter_review_mode_with_hint(&mut self, hint: String, from_replay: bool) {
        if self.review.pre_review_token_info.is_none() {
            self.review.pre_review_token_info = Some(self.token_info.clone());
        }
        if !from_replay && !self.bottom_pane.is_task_running() {
            self.bottom_pane.set_task_running(/*running*/ true);
        }
        self.review.is_review_mode = true;
        if !from_replay {
            self.bottom_pane.ensure_status_indicator();
        }
        let banner = format!(">> Code review started: {hint} <<");
        self.add_to_history(history_cell::new_review_status_line(banner));
        self.request_redraw();
    }

    fn exit_review_mode_after_item(&mut self) {
        self.flush_answer_stream_with_separator();
        self.flush_interrupt_queue();
        self.flush_active_cell();
        self.reset_review_mode();
        self.add_to_history(history_cell::new_review_status_line(
            "<< Code review finished >>".to_string(),
        ));
        self.request_redraw();
    }

    fn remember_optimistic_user_message(&mut self, client_id: String) {
        if self.transcript.replayed_cloud_text.is_some() {
            self.transcript
                .optimistic_cloud_prompts
                .insert(client_id.clone());
        }
        self.last_rendered_user_message_client_id = Some(client_id);
    }

    fn on_committed_user_message(
        &mut self,
        items: &[UserInput],
        client_id: Option<&str>,
        from_replay: bool,
        turn_id: &str,
    ) {
        if let Some(input) = realtime::realtime_delegation_input(items) {
            if !from_replay && self.should_hide_realtime_delegation(turn_id) {
                return;
            }
            let input = realtime::realtime_delegation_display_text(input);
            let projected = [UserInput::Text {
                text: input,
                text_elements: Vec::new(),
            }];
            self.on_committed_user_message(&projected, client_id, from_replay, turn_id);
            return;
        }
        let cloud_items = self.mention_projection().annotate(items);
        let items = cloud_items.as_deref().unwrap_or(items);
        let display = Self::user_message_display_from_inputs(items);
        if from_replay {
            if self.review.is_review_mode {
                return;
            }
            let (mention_bindings, text_elements) = recalled_mentions(items);
            self.bottom_pane
                .record_replayed_user_message_history(HistoryEntry {
                    text: display
                        .editable_reply_text()
                        .unwrap_or_else(|| display.message.clone()),
                    text_elements,
                    local_image_paths: display.local_images.clone(),
                    remote_image_urls: display.remote_image_urls.clone(),
                    mention_bindings,
                    pending_pastes: Vec::new(),
                });
            self.on_user_message_display(display);
            return;
        }

        // Servers may omit media from receipts, so prefer the submission identity.
        let already_rendered = client_id.is_some()
            && self.last_rendered_user_message_client_id.as_deref() == client_id;
        let scope_to_turn = self.thread_params_mode == crate::ThreadParamsMode::Cloud
            && self.input_queue.has_unconfirmed_messages();
        let steers = &mut self.input_queue.pending_steers;
        let matching = match client_id {
            Some(id) => steers.iter().enumerate().position(|(index, pending)| {
                pending.client_id == id
                    && (pending.admitted_turn_id.is_some() || (index == 0 && !already_rendered))
            }),
            // Older app servers do not echo submission IDs.
            None if scope_to_turn => {
                let key = Self::pending_steer_compare_key_from_items(items);
                let index = steers
                    .iter()
                    .position(|s| s.admitted_turn_id.as_deref() == Some(turn_id));
                index.filter(|&i| !steers[i].needs_confirmation && steers[i].compare_key == key)
            }
            None => steers.front().and_then(|pending| {
                (pending.compare_key == Self::pending_steer_compare_key_from_items(items))
                    .then_some(0)
            }),
        };
        let already_rendered = client_id
            .is_some_and(|id| self.transcript.optimistic_cloud_prompts.remove(id))
            || already_rendered;
        if let Some(pending) = matching.and_then(|index| steers.remove(index)) {
            if steers.is_empty()
                && self.turn_lifecycle.steer_hint == SteerHint::Pending
                && self.turn_lifecycle.agent_turn_running
                && self.last_turn_id() == Some(turn_id)
                && !self.review.is_review_mode
            {
                self.turn_lifecycle.steer_hint = SteerHint::Acknowledged;
            }
            self.refresh_pending_input_preview();
            if !already_rendered {
                if !pending.optimistically_rendered {
                    let pending_display = user_message_display_for_history(
                        pending.user_message,
                        &pending.history_record,
                    );
                    self.on_user_message_display(pending_display);
                }
                // Later receipts carry the wire media, which may differ from the local attachment.
                self.last_rendered_user_message_display = Some(display);
                self.last_rendered_user_message_client_id = Some(pending.client_id);
            }
            if pending.needs_confirmation {
                self.maybe_send_next_queued_input();
            }
        } else if !already_rendered
            && !self.review.is_review_mode
            && self.last_rendered_user_message_display.as_ref() != Some(&display)
        {
            if self.transcript.recovering_cloud_prompt {
                self.on_committed_user_message(
                    items, client_id, /*from_replay*/ true, turn_id,
                );
            } else {
                self.on_user_message_display(display);
            }
        }
        if let Some(client_id) = client_id
            && self
                .input_queue
                .queued_user_messages
                .iter()
                .any(|message| message.unconfirmed_user_message_id() == Some(client_id))
        {
            self.reconcile_recovered_messages(&[client_id.to_string()]);
            self.maybe_send_next_queued_input();
        }
    }

    fn on_user_message_display(&mut self, display: UserMessageDisplay) {
        self.last_rendered_user_message_display = Some(display.clone());
        self.last_rendered_user_message_client_id = None;
        let cloud = self.transcript.replayed_cloud_text.is_some();
        let cloud_prompt_id = self.transcript.cloud_prompt_id.take().filter(|_| cloud);
        if !display.message.trim().is_empty()
            || !display.text_elements.is_empty()
            || !display.local_images.is_empty()
            || !display.remote_image_urls.is_empty()
        {
            self.add_to_history(
                history_cell::new_user_prompt(
                    display.message,
                    display.text_elements,
                    display.local_images,
                    display.remote_image_urls,
                )
                .with_async_replies(display.replies, self.config.cwd.as_path())
                .with_cloud_prompt_id(cloud_prompt_id),
            );
        }
    }

    /// Exit the UI immediately without waiting for shutdown.
    ///
    /// Prefer [`Self::request_quit_without_confirmation`] for user-initiated exits;
    /// this is mainly a fallback for shutdown completion or emergency exits.
    fn request_immediate_exit(&self) {
        self.app_event_tx.send(AppEvent::Exit(ExitMode::Immediate));
    }

    /// Request a shutdown-first quit.
    ///
    /// This is used for explicit quit commands (`/quit`, `/exit`, `/logout`) and for
    /// the double-press Ctrl+C/Ctrl+D quit shortcut.
    fn request_quit_without_confirmation(&self) {
        self.app_event_tx
            .send(AppEvent::Exit(ExitMode::ShutdownFirst));
    }

    pub(crate) fn show_shutdown_in_progress(&mut self) {
        self.bottom_pane.show_shutdown_in_progress();
    }

    pub(crate) fn frame_requester(&self) -> FrameRequester {
        self.frame_requester.clone()
    }

    pub(crate) fn request_redraw(&self) {
        self.frame_requester.schedule_frame();
    }

    fn bump_active_cell_revision(&mut self) {
        self.transcript.bump_active_cell_revision();
    }

    /// Mark the active cell as failed (✗) and flush it into history.
    fn finalize_active_cell_as_failed(&mut self) {
        if let Some(mut cell) = self.transcript.take_active_cell() {
            // Insert finalized cell into history and keep grouping consistent.
            if let Some(exec) = cell.as_any_mut().downcast_mut::<ExecCell>() {
                exec.mark_failed();
            } else if let Some(computer) = cell
                .as_any_mut()
                .downcast_mut::<history_cell::ComputerActivityCell>()
            {
                computer.mark_failed();
            }
            self.add_boxed_history(cell);
            self.request_pending_usage_output_insertion();
        }
    }

    pub(crate) fn set_pending_thread_approvals(&mut self, threads: Vec<String>) {
        self.bottom_pane.set_pending_thread_approvals(threads);
    }

    pub(crate) fn clear_thread_rename_block(&mut self) {
        self.thread_rename_block_message = None;
    }

    pub(crate) fn set_thread_rename_block_message(&mut self, message: impl Into<String>) {
        self.thread_rename_block_message = Some(message.into());
    }

    pub(crate) fn set_interrupted_turn_notice_mode(&mut self, mode: InterruptedTurnNoticeMode) {
        self.interrupted_turn_notice_mode = mode;
    }

    pub(crate) fn add_debug_config_output(&mut self) {
        self.add_to_history(crate::debug_config::new_debug_config_output(
            &self.config,
            self.session_network_proxy.as_ref(),
        ));
    }

    pub(crate) fn add_ps_output(&mut self) {
        let processes = self
            .unified_exec_processes
            .iter()
            .map(|process| history_cell::UnifiedExecProcessDetails {
                command_display: process.command_display.clone(),
                recent_chunks: process.recent_lines(),
            })
            .collect();
        self.add_to_history(history_cell::new_unified_exec_processes_output(processes));
    }

    fn clean_background_terminals(&mut self) {
        self.submit_op(AppCommand::clean_background_terminals());
        self.clear_background_terminals();
        self.add_info_message(
            "Stopping all background terminals.".to_string(),
            /*hint*/ None,
        );
    }

    fn plugins_for_mentions(&self) -> Option<&[PluginCapabilitySummary]> {
        if !self.config.features.enabled(Feature::Plugins) {
            return None;
        }

        self.bottom_pane.plugins().map(Vec::as_slice)
    }

    /// Build a placeholder header cell while the session is configuring.
    fn placeholder_session_header_cell(config: &Config) -> Box<dyn HistoryCell> {
        Box::new(
            history_cell::SessionHeaderHistoryCell::new(
                DEFAULT_MODEL_DISPLAY_NAME.to_string(),
                /*reasoning_effort*/ None,
                config.cwd.to_path_buf(),
                CODEX_CLI_VERSION,
            )
            .with_yolo_mode(history_cell::is_yolo_mode(config)),
        )
    }

    /// Merge the real session info cell with any placeholder header to avoid double boxes.
    fn apply_session_info_cell(&mut self, cell: history_cell::SessionInfoCell) {
        let mut session_info_cell = Some(Box::new(cell) as Box<dyn HistoryCell>);
        let merged_header = if let Some(active) = self.transcript.take_active_cell() {
            if active
                .as_any()
                .is::<history_cell::SessionHeaderHistoryCell>()
            {
                // Reuse the existing placeholder header to avoid rendering two boxes.
                if let Some(cell) = session_info_cell.take() {
                    self.transcript.active_cell = Some(cell);
                }
                true
            } else {
                self.transcript.active_cell = Some(active);
                false
            }
        } else {
            false
        };

        self.flush_active_cell();

        if !merged_header && let Some(cell) = session_info_cell {
            self.add_boxed_history(cell);
        }
    }

    /// A command run alongside a turn must not commit the live tool or answer.
    pub(crate) fn add_command_feedback(&mut self, result: Result<String, String>) {
        let cell = match result {
            Ok(message) => history_cell::new_info_event(message, /*hint*/ None),
            Err(message) => history_cell::new_error_event(message),
        };
        if self.is_user_turn_pending_or_running() {
            self.app_event_tx
                .send(AppEvent::InsertHistoryCell(Box::new(cell)));
        } else {
            self.add_to_history(cell);
        }
        self.request_redraw();
    }

    pub(crate) fn add_info_message(&mut self, message: String, hint: Option<String>) {
        self.add_to_history(history_cell::new_info_event(message, hint));
        self.request_redraw();
    }

    pub(crate) fn add_memories_enable_notice(&mut self) {
        self.add_to_history(history_cell::new_warning_event(
            MEMORIES_ENABLE_NOTICE.to_string(),
        ));
        self.request_redraw();
    }

    pub(crate) fn add_plain_history_lines(&mut self, lines: Vec<Line<'static>>) {
        self.add_boxed_history(Box::new(PlainHistoryCell::new(lines)));
        self.request_redraw();
    }

    pub(crate) fn add_warning_message(&mut self, message: String) {
        self.add_to_history(history_cell::new_warning_event(message));
        self.request_redraw();
    }

    pub(crate) fn add_server_version_warning(
        &mut self,
        notice: crate::status::remote_connection::ServerVersionNotice,
    ) {
        self.add_to_history(history_cell::new_server_version_warning(notice));
        self.request_redraw();
    }

    pub(crate) fn add_error_message(&mut self, message: String) {
        self.add_to_history(history_cell::new_error_event(message));
        self.request_redraw();
    }

    fn add_app_server_stub_message(&mut self, feature: &str) {
        warn!(feature, "stubbed unsupported TUI feature");
        self.add_error_message(format!("{feature}: {TUI_STUB_MESSAGE}"));
    }

    /// Begin the asynchronous MCP inventory flow: show a loading spinner and
    /// request the app-server fetch via `AppEvent::FetchMcpInventory`.
    ///
    /// The spinner lives in `active_cell` and is cleared by
    /// [`clear_mcp_inventory_loading`] once the result arrives.
    pub(crate) fn add_mcp_output(&mut self, detail: McpServerStatusDetail) {
        self.flush_answer_stream_with_separator();
        self.flush_active_cell();
        self.transcript.active_cell = Some(Box::new(history_cell::new_mcp_inventory_loading(
            self.local_settings.tui.animations && self.local_settings.tui.effects.progress,
        )));
        self.bump_active_cell_revision();
        self.request_redraw();
        self.app_event_tx.send(AppEvent::FetchMcpInventory {
            detail,
            thread_id: self.thread_id(),
        });
    }

    /// Remove the MCP loading spinner if it is still the active cell.
    ///
    /// Uses `Any`-based type checking so that a late-arriving inventory result
    /// does not accidentally clear an unrelated cell that was set in the meantime.
    pub(crate) fn clear_mcp_inventory_loading(&mut self) {
        let Some(active) = self.transcript.active_cell.as_ref() else {
            return;
        };
        if !active
            .as_any()
            .is::<history_cell::McpInventoryLoadingCell>()
        {
            return;
        }
        self.transcript.active_cell = None;
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    pub(crate) fn on_mcp_server_names(&mut self, id: uuid::Uuid, names: Option<Vec<String>>) {
        self.bottom_pane.on_mcp_server_names(id, names);
    }

    /// Forward file-search results to the bottom pane.
    pub(crate) fn apply_file_search_result(&mut self, query: String, matches: Vec<FileMatch>) {
        self.bottom_pane.on_file_search_result(query, matches);
    }

    /// Return the markdown body width available to an active stream.
    ///
    /// Streaming controllers render only the message body, while history cells add bullets,
    /// gutters, or plan padding around that body. Callers pass the reserved columns for that
    /// wrapper so live output uses the same width that finalized cells will use during reflow.
    fn current_stream_width(&self, reserved_cols: usize) -> Option<usize> {
        self.last_rendered_width.get().and_then(|width| {
            if width == 0 {
                None
            } else {
                let width = usize::from(self.history_wrap_width(width));
                Some(crate::width::usable_content_width(width, reserved_cols).unwrap_or(1))
            }
        })
    }

    pub(crate) fn raw_output_mode(&self) -> bool {
        self.raw_output_mode
    }

    pub(crate) fn history_render_mode(&self) -> HistoryRenderMode {
        if self.raw_output_mode {
            HistoryRenderMode::Raw
        } else {
            HistoryRenderMode::Rich
        }
    }

    pub(crate) fn set_raw_output_mode(&mut self, enabled: bool) {
        self.raw_output_mode = enabled;
        self.local_settings.tui.raw_output_mode = enabled;
        let render_mode = self.history_render_mode();
        if let Some(controller) = self.stream_controller.as_mut() {
            controller.set_render_mode(render_mode);
        }
        if let Some(controller) = self.plan_stream_controller.as_mut() {
            controller.set_render_mode(render_mode);
        }
        self.refresh_status_surfaces();
    }

    pub(crate) fn raw_output_mode_notice(enabled: bool) -> &'static str {
        if enabled {
            "Raw output mode on: transcript text is shown for clean terminal selection."
        } else {
            "Raw output mode off: rich transcript rendering restored."
        }
    }

    pub(crate) fn set_raw_output_mode_and_notify(&mut self, enabled: bool) {
        self.set_raw_output_mode(enabled);
        self.add_info_message(
            Self::raw_output_mode_notice(enabled).to_string(),
            /*hint*/ None,
        );
    }

    pub(crate) fn toggle_raw_output_mode_and_notify(&mut self) -> bool {
        let enabled = !self.raw_output_mode;
        self.set_raw_output_mode_and_notify(enabled);
        enabled
    }

    /// Update resize-sensitive chat widget state after the terminal width changes.
    ///
    /// Live stream wrapping stays consistent with the current viewport while finalized transcript
    /// rebuilding runs through app-level resize reflow.
    pub(crate) fn on_terminal_resize(&mut self, width: u16) {
        let had_rendered_width = self.last_rendered_width.get().is_some();
        self.last_rendered_width.set(Some(width));
        let stream_width = self.current_stream_width(/*reserved_cols*/ 2);
        let plan_stream_width = self.current_stream_width(/*reserved_cols*/ 4);
        if let Some(controller) = self.stream_controller.as_mut() {
            controller.set_width(stream_width);
        }
        if let Some(controller) = self.plan_stream_controller.as_mut() {
            controller.set_width(plan_stream_width);
        }
        self.sync_active_stream_tail();
        if !had_rendered_width {
            self.request_redraw();
        }
    }

    /// Reflow at the allocated conversation width and report any presentation-only revision change.
    pub(crate) fn resize_owned_conversation(&mut self, width: u16) -> Option<(u64, u64)> {
        if self.last_rendered_width.get() == Some(width) {
            return None;
        }
        let previous = self.transcript.active_cell_revision;
        self.on_terminal_resize(width);
        let reflowed = self.transcript.active_cell_revision;
        (previous != reflowed).then_some((previous, reflowed))
    }

    /// Whether an agent message stream is active (not a plan stream).
    pub(crate) fn has_active_agent_stream(&self) -> bool {
        self.stream_controller.is_some()
    }

    /// Whether a proposed-plan stream is active.
    pub(crate) fn has_active_plan_stream(&self) -> bool {
        self.plan_stream_controller.is_some()
    }

    fn is_plan_streaming_in_tui(&self) -> bool {
        self.plan_stream_controller.is_some()
    }

    pub(crate) fn composer_is_empty(&self) -> bool {
        self.bottom_pane.composer_is_empty() && !self.bottom_pane.is_in_paste_burst()
    }

    pub(crate) fn composer_is_vim_enabled(&self) -> bool {
        self.bottom_pane.composer_is_vim_enabled()
    }

    #[cfg(test)]
    pub(crate) fn is_task_running_for_test(&self) -> bool {
        self.bottom_pane.is_task_running()
    }

    pub(crate) fn toggle_vim_mode_and_notify(&mut self) {
        let enabled = self.bottom_pane.toggle_vim_enabled();
        let message = if enabled {
            "Vim mode enabled."
        } else {
            "Vim mode disabled."
        };
        self.add_info_message(message.to_string(), /*hint*/ None);
    }

    /// True when the UI is in the regular composer state with no running task,
    /// no modal overlay (e.g. approvals or status indicator), and no composer popups.
    /// In this state Esc-Esc backtracking is enabled.
    pub(crate) fn is_normal_backtrack_mode(&self) -> bool {
        self.bottom_pane.is_normal_backtrack_mode()
    }

    pub(crate) fn should_handle_vim_insert_escape(&self, key_event: KeyEvent) -> bool {
        self.bottom_pane
            .composer_should_handle_vim_insert_escape(key_event)
    }

    pub(crate) fn insert_str(&mut self, text: &str) {
        self.bottom_pane.insert_str(text);
    }

    pub(crate) fn set_remote_image_urls(&mut self, remote_image_urls: Vec<Arc<str>>) {
        self.bottom_pane.set_remote_image_urls(remote_image_urls);
    }

    fn take_remote_image_urls(&mut self) -> Vec<Arc<str>> {
        self.bottom_pane.take_remote_image_urls()
    }

    #[cfg(test)]
    pub(crate) fn remote_image_urls(&self) -> Vec<Arc<str>> {
        self.bottom_pane.remote_image_urls()
    }

    #[cfg(test)]
    pub(crate) fn pending_thread_approvals(&self) -> &[String] {
        self.bottom_pane.pending_thread_approvals()
    }

    pub(crate) fn has_active_view(&self) -> bool {
        self.bottom_pane.has_active_view()
    }

    pub(crate) fn has_active_modal(&self) -> bool {
        self.bottom_pane.has_active_modal()
    }

    pub(crate) fn queued_prompt_needs_draw(&self) -> bool {
        self.bottom_pane.queued_prompt_needs_draw()
    }

    /// Keep stale input blocked while a pending terminal drain defers the frame.
    pub(crate) fn begin_prompt_draw(&mut self) {
        self.bottom_pane.begin_prompt_draw();
    }

    pub(crate) fn show_esc_backtrack_hint(&mut self) {
        self.bottom_pane.show_esc_backtrack_hint();
    }

    pub(crate) fn clear_esc_backtrack_hint(&mut self) {
        self.bottom_pane.clear_esc_backtrack_hint();
    }

    fn refresh_skills_for_current_cwd(&mut self, force_reload: bool) {
        self.submit_op(AppCommand::list_skills(
            self.session_cwd().clone(),
            force_reload,
        ));
    }

    /// Forward a command directly to codex.
    pub(crate) fn submit_op<T>(&mut self, op: T) -> bool
    where
        T: Into<AppCommand>,
    {
        let op: AppCommand = op.into();
        if self.cloud_connection_pending() || self.rejects_misalignment_policy_op(&op) {
            return false;
        }
        if self.blocks_direct_input
            && matches!(
                &op,
                AppCommand::UserTurn { .. } | AppCommand::Review { .. } | AppCommand::Compact
            )
        {
            self.add_error_message(if let Some(reason) = self.read_only_thread {
                reason.message().to_string()
            } else {
                PARENT_OWNED_INPUT_MESSAGE.to_string()
            });
            return false;
        }
        self.prepare_local_op_submission(&op);
        if op.is_review() && !self.bottom_pane.is_task_running() {
            self.bottom_pane.set_task_running(/*running*/ true);
        }
        match &self.codex_op_target {
            CodexOpTarget::Direct(codex_op_tx) => {
                let is_review = op.is_review();
                if let Err(e) = codex_op_tx.send(op) {
                    tracing::error!("failed to submit op: {e}");
                    return false;
                }
                if is_review {
                    self.on_review_started();
                }
            }
            CodexOpTarget::AppEvent => {
                if self.app_event_tx.routes_to_view()
                    && let AppCommand::UserTurn {
                        client_user_message_id,
                        ..
                    } = &op
                {
                    self.input_queue
                        .awaiting_dispatch
                        .push((client_user_message_id.clone(), Default::default()));
                }
                self.app_event_tx.send(AppEvent::CodexOp(op));
            }
        }
        true
    }

    fn append_message_history_entry(&self, text: String) {
        let Some(thread_id) = self.thread_id else {
            tracing::warn!("failed to append to message history: no active thread id");
            return;
        };
        self.app_event_tx
            .send(AppEvent::AppendMessageHistoryEntry { thread_id, text });
    }

    pub(crate) fn prepare_local_op_submission(&mut self, op: &AppCommand) {
        if matches!(
            op,
            AppCommand::Compact
                | AppCommand::Review { .. }
                | AppCommand::RunUserShellCommand { .. }
        ) {
            self.input_queue.user_turn_pending_start = true;
        }
        if matches!(op, AppCommand::Interrupt) && self.turn_lifecycle.agent_turn_running {
            if let Some(controller) = self.stream_controller.as_mut() {
                controller.clear_queue();
            }
            if let Some(controller) = self.plan_stream_controller.as_mut() {
                controller.clear_queue();
            }
            self.clear_active_stream_tail();
            self.request_redraw();
        }
    }

    pub(crate) fn refresh_plugin_mentions(&mut self) {
        self.bottom_pane
            .set_cloud_plugin_refresh(self.thread_params_mode == crate::ThreadParamsMode::Cloud);
        if !self.config.features.enabled(Feature::Plugins) {
            self.bottom_pane.set_plugin_mentions(/*plugins*/ None);
            return;
        }

        self.app_event_tx.send(AppEvent::RefreshPluginMentions);
    }

    pub(crate) fn cloud_sign_in_changed(error: &color_eyre::Report) -> bool {
        matches!(
            error.downcast_ref::<TypedRequestError>(),
            Some(TypedRequestError::Transport { source, .. })
                if matches!(source.get_ref(), Some(cause) if cause.is::<CloudRecoverySignInChanged>())
        )
    }

    pub(crate) fn on_plugin_mentions_loaded(
        &mut self,
        result: color_eyre::Result<Option<Vec<PluginCapabilitySummary>>>,
    ) {
        let plugins = match result {
            Ok(plugins) => plugins,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "plugin/installed failed while refreshing plugin mention candidates"
                );
                if self.thread_params_mode != crate::ThreadParamsMode::Cloud
                    || !Self::cloud_sign_in_changed(&error)
                {
                    return;
                }
                None
            }
        };
        if self.bottom_pane.plugins() == plugins.as_ref() {
            return;
        }
        self.bottom_pane.set_plugin_mentions(plugins);
    }

    pub(crate) fn sync_plugin_mentions_config(&mut self, config: &Config) {
        let pets_were_enabled = self.pets_enabled();
        self.config.features = config.features.clone();
        if self.pets_enabled() != pets_were_enabled {
            self.sync_pets_enabled();
        }
        self.bottom_pane
            .set_dot_command_enabled(config.features.enabled(Feature::TuiDots));
        self.needs_config_rebuild |= self.config.config_layer_stack != config.config_layer_stack;
        self.config.config_layer_stack = config.config_layer_stack.clone();
        self.config.memories = config.memories.clone();
        self.sync_mentions_v2_enabled();
    }

    pub(crate) fn token_usage(&self) -> TokenUsage {
        self.token_info
            .as_ref()
            .map(|ti| ti.total_token_usage.clone())
            .unwrap_or_default()
    }

    pub(crate) fn restored_running_turn_id(&self) -> Option<&str> {
        self.last_turn_id()
            .filter(|_| self.turn_lifecycle.running_from_history)
    }

    pub(crate) fn last_turn_id(&self) -> Option<&str> {
        self.turn_lifecycle.last_turn_id.as_deref()
    }

    pub(crate) fn thread_id(&self) -> Option<ThreadId> {
        self.thread_id.or(self.pending_cloud_thread)
    }

    pub(crate) fn thread_name(&self) -> Option<String> {
        self.thread_name.clone()
    }

    /// Returns the current thread's precomputed rollout path.
    ///
    /// For fresh non-ephemeral threads this path may exist before the file is
    /// materialized; rollout persistence is deferred until the first user
    /// message is recorded.
    pub(crate) fn rollout_path(&self) -> Option<PathBuf> {
        self.current_rollout_path.clone()
    }

    /// Returns a cache key describing the current in-flight cells for the transcript overlay.
    ///
    /// `Ctrl+T` renders committed transcript cells plus a render-only live tail derived from the
    /// active cell, realtime cells, and live hints. The overlay uses this key to decide
    /// whether it must recompute its cached tail. When there are no live cells, this
    /// returns `None` so the overlay can drop the tail entirely.
    ///
    /// Sources backed by external mutable state disable reuse even when revision and animation
    /// tick are unchanged. Stable sources still require a revision bump when their content changes.
    pub(crate) fn active_cell_transcript_key(&self) -> Option<ActiveCellTranscriptKey> {
        let cell = self.transcript.active_cell.as_deref();
        let mut sources = cell
            .into_iter()
            .chain(self.live_auxiliary_cells())
            .peekable();
        sources.peek()?;
        let mut realtime_cells = self.realtime_conversation.live_transcript_cells();
        Some(ActiveCellTranscriptKey {
            cacheable: sources.all(HistoryCell::has_stable_transcript_height),
            revision: self.transcript.active_cell_revision,
            is_stream_continuation: cell.is_some_and(HistoryCell::is_stream_continuation),
            animation_tick: cell
                .and_then(HistoryCell::transcript_animation_tick)
                .or_else(|| realtime_cells.find_map(|cell| cell.transcript_animation_tick())),
        })
    }

    /// Returns the active cell's annotated transcript lines for a given terminal width.
    ///
    /// This is a convenience for the transcript overlay live-tail path, and it intentionally
    /// filters out empty results so the overlay can treat "nothing to render" as "no tail". Callers
    /// should pass the same width the overlay uses; using a different width will cause wrapping
    /// mismatches between the main viewport and the transcript overlay.
    pub(crate) fn active_cell_transcript_hyperlink_lines(
        &self,
        width: u16,
    ) -> Option<Vec<HyperlinkLine>> {
        self.active_cell_hyperlink_lines_with(width, |cell, width| {
            cell.transcript_hyperlink_lines(width)
        })
    }

    #[cfg(test)]
    pub(crate) fn active_cell_transcript_lines(&self, width: u16) -> Option<Vec<Line<'static>>> {
        self.active_cell_transcript_hyperlink_lines(width)
            .map(crate::terminal_hyperlinks::visible_lines)
    }

    /// Return a reference to the widget's current config (includes any
    /// runtime overrides applied via TUI, e.g., model or approval policy).
    pub(crate) fn config_ref(&self) -> &Config {
        &self.config
    }

    #[cfg(test)]
    pub(crate) fn status_line_text(&self) -> Option<String> {
        self.status_line_content().map(|status| {
            status
                .as_native()
                .expect("native status line")
                .line
                .to_string()
        })
    }

    pub(crate) fn status_line_content(&self) -> Option<&crate::bottom_pane::StatusLine> {
        self.bottom_pane.status_line_content()
    }

    pub(crate) fn clear_token_usage(&mut self) {
        self.token_info = None;
    }
}

fn has_websocket_timing_metrics(summary: RuntimeMetricsSummary) -> bool {
    summary.responses_api_overhead_ms > 0
        || summary.responses_api_inference_time_ms > 0
        || summary.responses_api_engine_iapi_ttft_ms > 0
        || summary.responses_api_engine_service_ttft_ms > 0
        || summary.responses_api_engine_iapi_tbt_ms > 0.0
        || summary.responses_api_engine_service_tbt_ms > 0.0
}

impl Drop for ChatWidget {
    fn drop(&mut self) {
        let had_live_peer = self.realtime_conversation.handle.is_some();
        if let Some(thread_id) = self.reset_realtime_conversation()
            && had_live_peer
        {
            self.app_event_tx
                .send(AppEvent::StopRealtimeConversation { thread_id });
        }
    }
}

const PLACEHOLDER: &str = "Ask Codex to do anything";
const SIDE_PLACEHOLDER: &str = "Ask a follow-up question";

// Extract the first bold (Markdown) element in the form **...** from `s`.
// Returns the inner text if found; otherwise `None`.
pub(crate) fn extract_first_bold(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'*' {
            let start = i + 2;
            let mut j = start;
            while j + 1 < bytes.len() {
                if bytes[j] == b'*' && bytes[j + 1] == b'*' {
                    // Found closing **
                    let inner = &s[start..j];
                    let trimmed = inner.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    } else {
                        return None;
                    }
                }
                j += 1;
            }
            // No closing; stop searching (wait for more deltas)
            return None;
        }
        i += 1;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests;
