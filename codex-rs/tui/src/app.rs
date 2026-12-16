//! Top-level TUI application state and runtime wiring.
//!
//! This module owns the `App` struct, shared imports, and the high-level run loop that coordinates
//! the focused app submodules.

pub(crate) use self::agents_overview::PendingWorktree;
pub(crate) use self::conversation_workspace::DraftCommandCenter;
use crate::AppServerTarget;
use crate::app_backtrack::BacktrackState;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_event::ExitMode;
use crate::app_event::FeedbackCategory;
use crate::app_event::HistoryLookupResponse;
use crate::app_event::PermissionProfileSelection;
use crate::app_event::PluginLocation;
use crate::app_event::PluginRemoteSectionError;
use crate::app_event::RateLimitRefreshOrigin;
use crate::app_event::RateLimitSource;
use crate::app_event::RunningTaskExitAction;
use crate::app_event::ThreadTitleDestination;
#[cfg(target_os = "windows")]
use crate::app_event::WindowsSandboxEnableMode;
use crate::app_event_sender::AppEventSender;
use crate::app_server_session::AppServerBootstrap;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::AppServerStartedThread;
use crate::app_server_session::TurnPermissionsOverride;
use crate::app_server_session::app_server_rate_limit_snapshots;
use crate::bottom_pane::AppLinkViewParams;
use crate::bottom_pane::ApplyPatchApprovalRequest;
use crate::bottom_pane::ApprovalRequest;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::ExecApprovalRequest;
use crate::bottom_pane::FeedbackAudience;
use crate::bottom_pane::McpElicitationApprovalRequest;
use crate::bottom_pane::McpServerElicitationFormRequest;
use crate::bottom_pane::PermissionsApprovalRequest;
use crate::bottom_pane::RestrictedInputMode;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::popup_consts::standard_popup_hint_line;
use crate::chatwidget::ChatWidget;
use crate::chatwidget::ClipboardPasteContext;
use crate::chatwidget::ExternalEditorState;
use crate::chatwidget::ReplayKind;
use crate::chatwidget::ThreadInputState;
use crate::cwd_prompt::CwdPromptAction;
use crate::diff_render::DiffSummary;
use crate::exec_command::split_command_string;
use crate::exec_command::strip_bash_lc_and_escape;
use crate::external_editor;
use crate::file_search::FileSearchManager;
use crate::history_cell;
use crate::history_cell::HistoryCell;
#[cfg(not(debug_assertions))]
use crate::history_cell::UpdateAvailableHistoryCell;
use crate::hooks_rpc::HookTrustUpdate;
use crate::key_hint::KeyBinding;
use crate::key_hint::KeyBindingListExt;
use crate::keymap::KeyChordMatcher;
use crate::keymap::RuntimeKeymap;
use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigBuilder;
use crate::legacy_core::config::ConfigOverrides;
use crate::legacy_core::config::PermissionProfileSnapshot;
use crate::legacy_core::config::edit::ConfigEditsBuilder;
use crate::managed_new_thread_defaults::apply_managed_new_thread_defaults;
use crate::model_catalog::ModelCatalog;
use crate::model_migration::ModelMigrationOutcome;
use crate::model_migration::migration_copy_for_models;
use crate::model_migration::run_model_migration_prompt;
use crate::multi_agents::agent_picker_status_dot_spans;
use crate::multi_agents::format_agent_picker_item_name;
use crate::multi_agents::next_agent_shortcut_matches;
use crate::multi_agents::previous_agent_shortcut_matches;
use crate::multi_agents::sub_agent_activity_display;
use crate::pager_overlay::Overlay;
use crate::render::highlight::highlight_bash_to_lines;
use crate::render::renderable::Renderable;
use crate::resume_picker::SessionSelection;
use crate::resume_picker::SessionTarget;
use crate::session_state::ThreadSessionState;
use crate::startup_draft::StartupDraftPump;
use crate::terminal_capabilities::user_agent;
#[cfg(test)]
use crate::test_support::PathBufExt;
#[cfg(test)]
use crate::test_support::test_path_buf;
#[cfg(test)]
use crate::test_support::test_path_display;
use crate::token_usage::TokenUsage;
use crate::tui;
use crate::tui::TuiEvent;
use crate::update_action::UpdateAction;
use crate::version::CODEX_CLI_VERSION;
use crate::workspace_command::AppServerWorkspaceCommandRunner;
use crate::workspace_command::WorkspaceCommandRunner;
use codex_ansi_escape::ansi_escape_line;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::AddCreditsNudgeCreditType;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::CodexErrorInfo as AppServerCodexErrorInfo;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::ConfigReadResponse;
use codex_app_server_protocol::ConfigValueWriteParams;
use codex_app_server_protocol::ConfigWriteResponse;
use codex_app_server_protocol::FeedbackUploadParams;
use codex_app_server_protocol::GetAccountRateLimitsResponse;
use codex_app_server_protocol::HooksListEntry;
use codex_app_server_protocol::ListMcpServerStatusParams;
use codex_app_server_protocol::ListMcpServerStatusResponse;
use codex_app_server_protocol::McpServerStatus;
use codex_app_server_protocol::McpServerStatusDetail;
use codex_app_server_protocol::MergeStrategy;
use codex_app_server_protocol::PluginInstallParams;
use codex_app_server_protocol::PluginInstallResponse;
use codex_app_server_protocol::PluginListMarketplaceKind;
use codex_app_server_protocol::PluginListParams;
use codex_app_server_protocol::PluginListResponse;
use codex_app_server_protocol::PluginMarketplaceEntry;
use codex_app_server_protocol::PluginReadParams;
use codex_app_server_protocol::PluginReadResponse;
use codex_app_server_protocol::PluginUninstallParams;
use codex_app_server_protocol::PluginUninstallResponse;
use codex_app_server_protocol::SandboxMode as AppServerSandboxMode;
use codex_app_server_protocol::SendAddCreditsNudgeEmailParams;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::SkillErrorInfo;
use codex_app_server_protocol::SkillsListParams;
use codex_app_server_protocol::SkillsListResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadLoadedListParams;
use codex_app_server_protocol::ThreadMemoryMode;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadStartSource;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::WriteStatus;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_config::types::ApprovalsReviewer;
use codex_config::types::MemoriesToml;
use codex_config::types::ModelAvailabilityNuxConfig;
use codex_exec_server::EnvironmentManager;
use codex_features::Feature;
use codex_features::FeaturesToml;
use codex_models_manager::model_presets::HIDE_GPT_5_1_CODEX_MAX_MIGRATION_PROMPT_CONFIG;
use codex_models_manager::model_presets::HIDE_GPT5_1_MIGRATION_PROMPT_CONFIG;
use codex_otel::SessionTelemetry;
use codex_otel::TelemetryAuthMode;
use codex_protocol::ThreadId;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ModelAvailabilityNux;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelUpgrade;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_rollout::StateDbHandle;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_approval_presets::builtin_permission_profile_for_active_permission_profile;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEventKind;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;
use tokio::select;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toml::Value as TomlValue;
use uuid::Uuid;
mod account_status;
mod agent_message_consolidation;
mod agent_navigation;
mod agent_picker;
mod agent_status_feed;
#[cfg(any(unix, windows))]
mod agents_overview;
mod agents_overview_actions;
mod agents_overview_archive;
mod agents_overview_details;
pub(crate) mod agents_overview_discovery;
pub(crate) mod agents_overview_pins;
mod agents_overview_preload;
mod agents_overview_threads;
mod agents_overview_usage;
mod agents_overview_view;
pub(crate) use agents_overview::AGENTS_OVERVIEW_VIEW_ID;
mod activity_groups;
mod app_server_event_targets;
mod app_server_events;
pub(crate) mod app_server_requests;
mod app_server_thread_ownership;
mod backend_banner_fallback;
mod backend_events;
mod backend_preferences;
mod backend_registry;
mod backend_threads;
use backend_threads::BackendThreads;
pub(crate) mod backend_selection;
pub(crate) mod backend_sessions;
mod background_requests;
mod cloud_environments;
mod cloud_open;
mod cloud_rows;
mod cloud_switch_wait;
mod dynamic_tool_tasks;
#[cfg(test)]
pub(crate) use cloud_switch_wait::wait_for_cloud_switch;
mod composer_hints;
mod config_panel;
mod config_persistence;
mod connector_mentions;
mod conversation_workspace;
mod daemon_menu;
mod daybreak;
mod dots;
mod empty_state_policy;
mod event_dispatch;
mod exit_summary;
mod experimental_features;
mod feedback_upload;
mod file_change_approvals;
mod history_pagination;
mod history_ui;
mod input;
mod link_hover;
mod loaded_threads;
mod managed_worktree_creation;
mod misalignment_policy;
mod model_defaults;
mod model_welcome;
pub(crate) use model_welcome::ModelWelcome;
mod new_session;
mod quick_dials;
pub(crate) mod remote_control;
mod turn_tips;
pub(crate) use new_session::has_launch_setting;
mod archived_thread;
mod clipboard;
mod footer_selection;
mod native_history;
mod owned_transcript;
mod pending_interactive_replay;
mod permission_shortcuts;
mod pets;
mod platform_actions;
mod plugin_mentions;
pub(crate) mod provider;
mod rate_limit_refresh;
mod realtime_delivery;
mod realtime_settings;
mod reasoning_replay;
mod recap;
mod reconnect;
mod replay_filter;
mod resize_reflow;
mod resume_config;
mod resume_preparation;
mod rex_links;
mod right_click_paste;
mod root_view;
mod status_line_settings;
mod statusline_picker;
pub(crate) use right_click_paste::PasteEnvironment;
mod pane_motion;
mod safety_buffering;
mod safety_recourse;
mod server_version_notice;
mod session_lifecycle;
mod session_picker;
mod side;
mod side_focus;
mod side_pane;
mod sidebar;
mod sidebar_close;
mod sidebar_document;
mod sidebar_files;
mod sidebar_input;
pub(crate) mod sidebar_loading;
mod sidebar_model_documents;
#[cfg(all(test, not(windows)))]
#[path = "app/sidebar_open_in_codex_tests.rs"]
mod sidebar_open_in_codex_tests;
mod sidebar_subagents;
mod sidebar_visibility;
mod startup;
pub(crate) mod startup_bootstrap;
mod startup_prompts;
mod startup_warnings;
pub(crate) mod thread_attachment;
mod thread_event_buffer;
mod thread_events;
mod thread_goal_actions;
mod thread_links;
mod thread_open;
use thread_open::ThreadOpenState;
mod thread_rename;
use thread_rename::RenameOrigin;
mod task_agents;
mod thread_routing;
mod thread_session_state;
mod thread_settings;
mod thread_title;
mod thread_view_lifecycle;
pub(crate) mod thread_views;
mod transcript_export;
pub(crate) use transcript_export::ExportConflict;
mod tui_mode_picker;
mod user_turn_submission;
mod user_verification;
mod user_verification_errors;
mod user_verification_requests;
mod view_history;
mod view_routing;
mod voice_owner;
#[cfg(test)]
#[path = "app/warnings_tests.rs"]
mod warnings_tests;
mod working_directory;
mod workspace_hud;

use self::agent_navigation::AgentNavigationDirection;
use self::agent_navigation::AgentNavigationState;
use self::app_server_requests::PendingAppServerRequests;
use self::loaded_threads::find_loaded_subagent_threads;
use self::pending_interactive_replay::PendingInteractiveReplayState;
pub(crate) use self::platform_actions::WindowsSandboxHost;
use self::platform_actions::*;
use self::side::SideParentStatus;
use self::side::SideParentStatusChange;
use self::side::SideThreadState;
use self::startup_prompts::*;
pub(crate) use self::thread_events::ThreadInterruptFailure;
use self::thread_events::*;
use self::thread_views::ParkedView;
use self::thread_views::ThreadView;
use self::thread_views::ThreadViews;

const EXTERNAL_EDITOR_HINT: &str = "Save and close external editor to continue.";
const THREAD_EVENT_CHANNEL_CAPACITY: usize = 32768;

enum ThreadInteractiveRequest {
    AppLink(AppLinkViewParams),
    Approval(ApprovalRequest),
    McpServerElicitation(McpServerElicitationFormRequest),
    UserVerification {
        thread_id: ThreadId,
        request: crate::bottom_pane::user_verification::UserVerificationRequest,
    },
}

/// Extracts `receiver_thread_ids` from collab agent tool-call notifications.
///
/// Only `ItemStarted` and `ItemCompleted` notifications with a `CollabAgentToolCall` item carry
/// receiver thread ids. All other notification variants return `None`.
fn collab_receiver_thread_ids(notification: &ServerNotification) -> Option<&[String]> {
    match notification {
        ServerNotification::ItemStarted(notification) => match &notification.item.payload {
            ThreadItemPayload::CollabAgentToolCall {
                receiver_thread_ids,
                ..
            } => Some(receiver_thread_ids),
            _ => None,
        },
        ServerNotification::ItemCompleted(notification) => match &notification.item.payload {
            ThreadItemPayload::CollabAgentToolCall {
                receiver_thread_ids,
                ..
            } => Some(receiver_thread_ids),
            _ => None,
        },
        _ => None,
    }
}

fn sub_agent_activity_item(notification: &ServerNotification) -> Option<&ThreadItemPayload> {
    match notification {
        ServerNotification::ItemStarted(notification) => match &notification.item.payload {
            ThreadItemPayload::SubAgentActivity { .. } => Some(&notification.item.payload),
            _ => None,
        },
        ServerNotification::ItemCompleted(notification) => match &notification.item.payload {
            ThreadItemPayload::SubAgentActivity { .. } => Some(&notification.item.payload),
            _ => None,
        },
        _ => None,
    }
}

fn collab_receiver_is_not_found(
    notification: &ServerNotification,
    receiver_thread_id: &str,
) -> bool {
    match notification {
        ServerNotification::ItemCompleted(notification) => match &notification.item.payload {
            ThreadItemPayload::CollabAgentToolCall { agents_states, .. } => {
                agents_states.get(receiver_thread_id).is_some_and(|state| {
                    matches!(
                        &state.status,
                        codex_app_server_protocol::CollabAgentStatus::NotFound
                    )
                })
            }
            _ => false,
        },
        _ => false,
    }
}

fn default_exec_approval_decisions(
    network_approval_context: Option<&codex_app_server_protocol::NetworkApprovalContext>,
    proposed_execpolicy_amendment: Option<&codex_app_server_protocol::ExecPolicyAmendment>,
    proposed_network_policy_amendments: Option<
        &[codex_app_server_protocol::NetworkPolicyAmendment],
    >,
    additional_permissions: Option<&codex_app_server_protocol::AdditionalPermissionProfile>,
) -> Vec<codex_app_server_protocol::CommandExecutionApprovalDecision> {
    use codex_app_server_protocol::CommandExecutionApprovalDecision;
    use codex_app_server_protocol::NetworkPolicyRuleAction;

    if network_approval_context.is_some() {
        let mut decisions = vec![
            CommandExecutionApprovalDecision::Accept,
            CommandExecutionApprovalDecision::AcceptForSession,
        ];
        if let Some(amendment) = proposed_network_policy_amendments.and_then(|amendments| {
            amendments
                .iter()
                .find(|amendment| amendment.action == NetworkPolicyRuleAction::Allow)
        }) {
            decisions.push(
                CommandExecutionApprovalDecision::ApplyNetworkPolicyAmendment {
                    network_policy_amendment: amendment.clone(),
                },
            );
        }
        decisions.push(CommandExecutionApprovalDecision::Cancel);
        return decisions;
    }

    if additional_permissions.is_some() {
        return vec![
            CommandExecutionApprovalDecision::Accept,
            CommandExecutionApprovalDecision::Cancel,
        ];
    }

    let mut decisions = vec![CommandExecutionApprovalDecision::Accept];
    if let Some(execpolicy_amendment) = proposed_execpolicy_amendment {
        decisions.push(
            CommandExecutionApprovalDecision::AcceptWithExecpolicyAmendment {
                execpolicy_amendment: execpolicy_amendment.clone(),
            },
        );
    }
    decisions.push(CommandExecutionApprovalDecision::Cancel);
    decisions
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AutoReviewMode {
    approval_policy: AskForApproval,
    approvals_reviewer: ApprovalsReviewer,
    active_permission_profile: ActivePermissionProfile,
}

/// Enabling the Auto-review experiment in the TUI should also switch the
/// current `/permissions` settings to the matching Auto-review mode. Users
/// can still change `/permissions` afterward; this just assumes that opting into
/// the experiment means they want Auto-review enabled immediately.
fn auto_review_mode() -> AutoReviewMode {
    AutoReviewMode {
        approval_policy: AskForApproval::OnRequest,
        approvals_reviewer: ApprovalsReviewer::AutoReview,
        active_permission_profile: ActivePermissionProfile::new(
            BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
        ),
    }
}

#[cfg(test)]
impl AutoReviewMode {
    fn permission_profile(&self) -> PermissionProfile {
        builtin_permission_profile_for_active_permission_profile(&self.active_permission_profile)
            .expect("auto-review mode should use a built-in permission profile")
    }
}

/// Baseline cadence for periodic stream commit animation ticks.
///
/// Smooth-mode streaming drains one line per tick, so this interval controls
/// perceived typing speed for non-backlogged output.
const COMMIT_ANIMATION_TICK: Duration = tui::TARGET_FRAME_INTERVAL;

#[derive(Debug, Clone, Default)]
pub struct AppExitInfo {
    /// Keep Windows console Ctrl+C handled until the exit summary is printed.
    #[cfg(windows)]
    pub shutdown_ctrl_c: Option<Arc<tokio::signal::windows::CtrlC>>,
    pub token_usage: TokenUsage,
    pub thread_id: Option<ThreadId>,
    pub resume_hint: Option<ResumableThread>,
    pub disconnect_info: Option<DisconnectInfo>,
    pub archive_warnings: Vec<String>,
    pub update_action: Option<UpdateAction>,
    pub exit_reason: ExitReason,
}

impl AppExitInfo {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            exit_reason: ExitReason::Fatal(message.into()),
            ..Default::default()
        }
    }
}

pub use exit_summary::DisconnectInfo;
pub use exit_summary::ResumableThread;

#[derive(Clone, Copy)]
enum ThreadTransition {
    PromptReverted(ThreadId),
    DiscardTypeahead,
}

#[derive(Debug)]
pub(crate) enum AppRunControl {
    Continue,
    Exit(ExitReason),
}

#[derive(Debug, Clone, Default)]
pub enum ExitReason {
    #[default]
    UserRequested,
    TurnInterrupted,
    Fatal(String),
}

fn resumable_thread(
    thread_id: Option<ThreadId>,
    thread_name: Option<String>,
    rollout_path: Option<&Path>,
) -> Option<ResumableThread> {
    let thread_id = thread_id?;
    let rollout_path = rollout_path?;
    rollout_path_is_resumable(rollout_path).then_some(ResumableThread {
        thread_id,
        thread_name,
    })
}

fn rollout_path_is_resumable(rollout_path: &Path) -> bool {
    std::fs::metadata(rollout_path).is_ok_and(is_saved_rollout)
}

fn is_saved_rollout(metadata: std::fs::Metadata) -> bool {
    metadata.is_file() && metadata.len() > 0
}

#[derive(Debug, Default)]
struct InitialHistoryReplayBuffer {
    retained_lines: VecDeque<crate::terminal_hyperlinks::HyperlinkLine>,
    render_from_transcript_tail: bool,
    was_truncated: bool,
}

pub(crate) struct App {
    statusline_picker: Option<statusline_picker::StatuslinePicker>,
    statusline_metrics: crate::statusline_metrics::StatuslineMetrics,
    provider_writes: HashMap<crate::backend_id::BackendId, crate::model_catalog::ProviderWrite>,
    feature_write_lock: Arc<tokio::sync::Mutex<()>>,
    voice_settings_pending: bool,
    config_notification_test_generation: u64,
    config_notification_test_pending: Option<u64>,
    model_catalog: Arc<ModelCatalog>,
    pub(crate) session_telemetry: SessionTelemetry,
    terminal_size_tags: crate::terminal_size_telemetry::LaunchTags,
    pub(crate) app_event_tx: AppEventSender,
    backend_event_generations: HashMap<crate::backend_id::BackendId, uuid::Uuid>,
    backend_registry: backend_registry::BackendRegistry,
    pub(crate) thread_views: ThreadViews,
    model_offers: model_welcome::Introductions,
    workspace_command_runner: Option<WorkspaceCommandRunner>,
    /// Legacy bootstrap and server-setting inputs; local preferences live in `local_settings`.
    pub(crate) config: Config,
    realtime_call_client: Arc<crate::realtime_call::Client>,
    pub(crate) local_settings: crate::local_settings::LocalSettings,
    backend_preference_context: backend_selection::BackendPreferenceContext,
    launch_cwd: PathBuf,
    /// Resume anchor selected by `/cd`; ordinary resumes retain the immutable launch cwd.
    runtime_working_directory_override: Option<PathBuf>,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "retain the state runtime for the app lifetime")
    )]
    pub(crate) state_db: Option<StateDbHandle>,
    cli_kv_overrides: Vec<(String, TomlValue)>,
    harness_overrides: ConfigOverrides,
    loader_overrides: LoaderOverrides,
    cloud_config_bundle: CloudConfigBundleLoader,
    runtime_approval_policy_override: Option<RuntimeApprovalPolicyOverride>,
    runtime_approvals_reviewer_override: Option<ApprovalsReviewer>,
    runtime_permission_profile_override: Option<RuntimePermissionProfileOverride>,

    pub(crate) file_search: FileSearchManager,

    conversation_frame: owned_transcript::ConversationFrame,

    // Alternate-screen overlays: transcript, diff, and analytics.
    pub(crate) overlay: Option<Overlay>,
    pub(crate) retained_analytics: Option<Box<crate::analytics::AnalyticsView>>,
    pending_thread_switch_resets: usize,
    pending_input_drain: Option<ThreadTransition>,

    pub(crate) enhanced_keys_supported: bool,
    pub(crate) keymap: RuntimeKeymap,
    pub(crate) key_chord_matcher: KeyChordMatcher,
    routed_key_activation: Option<KeyBinding>,

    // Shared across ChatWidget instances so invalid status-line config warnings only emit once.
    status_line_invalid_items_warned: Arc<AtomicBool>,
    // Shared across ChatWidget instances so invalid terminal-title config warnings only emit once.
    terminal_title_invalid_items_warned: Arc<AtomicBool>,

    pub(crate) feedback: codex_feedback::CodexFeedback,
    tui_log_dir: crate::session_logs::LogSource,
    feedback_audience: FeedbackAudience,
    environment_manager: Arc<EnvironmentManager>,
    app_server_target: AppServerTarget,
    reconnect: reconnect::ReconnectState,
    pending_right_click_paste: Option<right_click_paste::PendingPaste>,
    right_click_paste_environment: right_click_paste::PasteEnvironment,
    /// Set when the user confirms an update; propagated on exit.
    daemon_cli_executable: Option<AbsolutePathBuf>,
    pub(crate) pending_update_action: Option<UpdateAction>,
    /// Retained through all loop exits so shutdown cannot interrupt stop followed by start.
    daemon_restart: Option<JoinHandle<anyhow::Result<codex_app_server_daemon::LifecycleOutput>>>,
    remote_control_pending: bool,

    /// Tracks the thread we intentionally shut down while exiting the app.
    ///
    /// When this matches the active thread, its `ShutdownComplete` should lead to
    /// process exit instead of being treated as an unexpected sub-agent death that
    /// triggers failover to the primary thread.
    ///
    /// This is thread-scoped state (`Option<ThreadId>`) instead of a global bool
    /// so shutdown events from other threads still take the normal failover path.
    pending_shutdown_exit_thread_id: Option<ThreadId>,

    windows_sandbox: WindowsSandboxState,

    threads: BackendThreads,
    background_voice: Option<voice_owner::BackgroundVoice>,
    /// Track title generation across thread switches and deduplicate automatic requests.
    /// Each pending Cloud title or dynamic-tool reply holds a receiver until its write finishes.
    cloud_title_shutdown: tokio::sync::watch::Sender<()>,
    agents_overview: agents_overview::AgentsOverviewState,
    saved_openings: sidebar_loading::Openings,
    model_preview_load: Option<uuid::Uuid>,
    zoomed_thread: Option<ThreadId>,
    /// Exact sidebar allocation at the terminal width where the width preset was applied.
    exact_sidebar_width: Option<(u16, u16)>,
    divider_drag: Option<side_pane::DividerDrag>,
    pane_resize: Option<side_pane::PaneResize>,
    passive_link_drag: Option<(ThreadId, Rect)>,
    sidebar_press: Option<side_focus::SidebarPress>,
    dynamic_tool_status_updates:
        tokio::sync::broadcast::Sender<codex_app_server_protocol::ThreadStatusChangedNotification>,
    pending_startup_thread_start: bool,
    pending_server_version_notice: Option<crate::status::remote_connection::ServerVersionNotice>,
    /// Opens the session picker after event dispatch returns, with a fresh stack.
    pending_open_resume_picker: bool,
    /// Runs a requested /cd after event dispatch returns, with a fresh stack.
    pending_working_directory_change: Option<working_directory::PendingWorkingDirectoryChange>,
    /// Starts worktree setup after the event handler returns, with a fresh stack.
    pending_start_managed_worktree: Option<(crate::app_event::ManagedWorktreeMode, Option<String>)>,
    pending_managed_worktree_creation: bool,
    /// Defers checkout completion and config loading until the event handler returns.
    pending_managed_worktree_created: Option<Box<crate::app_event::ManagedWorktreeCreated>>,
    /// Defers the saved-history fork until the event handler has returned.
    pending_managed_worktree_transition: Option<Box<crate::app_event::ManagedWorktreeTransition>>,
    /// Holds notifications until the new widget is attached on a fresh loop iteration.
    pending_managed_worktree_attach: Option<Box<working_directory::ManagedWorktreeAttach>>,
    /// Keeps protected screens quarantined until initialized chat receives genuine user input.
    startup_protected_input_boundary: bool,
    /// Keeps that boundary armed while an approval waits for the typing-idle timer or a visible
    /// modal's terminal input has not settled.
    startup_pending_protected_request: bool,
    /// Invalidates in-flight full rate-limit reads when a newer rolling hard stop arrives.
    account_email_request_id: Option<Box<account_status::AccountEmailRequestId>>,
    rate_limit_hard_stop_generation: u64,
    rate_limit_refresh_state: rate_limit_refresh::RateLimitRefreshState,
    pending_mcp_login_start: Option<PendingMcpLoginStart>,
    // Login ID -> requested server and environment. Retrying one target keeps other logins alive.
    active_mcp_login_ids: HashMap<String, (String, Option<String>)>,
    // Serialize plugin enablement writes per plugin so stale completions cannot
    // overwrite a newer toggle, even if the plugin is toggled from different
    // cwd contexts.
    pending_plugin_enabled_writes: HashMap<String, Option<bool>>,
    // Serialize hook enablement writes per hook so stale completions cannot
    // persist an older toggle after a newer one.
    pending_hook_enabled_writes: HashMap<String, Option<bool>>,
    // App fixtures keep their home alive across widget replacement; drop it last.
    #[cfg(test)]
    _test_codex_home: Option<tempfile::TempDir>,
}

struct PendingMcpLoginStart {
    request_id: String,
    name: String,
    environment_id: Option<String>,
    thread_id: ThreadId,
    completions: Vec<codex_app_server_protocol::McpServerOauthLoginCompletedNotification>,
}

#[derive(Debug, Clone, PartialEq)]
struct RuntimePermissionProfileOverride {
    permission_profile: PermissionProfile,
    active_permission_profile: Option<ActivePermissionProfile>,
    network: Option<crate::legacy_core::config::NetworkProxySpec>,
    turn_override: RuntimePermissionProfileTurnOverride,
}

/// Separates user choices from settings inherited when attaching to another task.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RuntimeApprovalPolicyOverride {
    Explicit(AskForApproval),
    Restored(AskForApproval),
}

impl RuntimeApprovalPolicyOverride {
    fn policy(self) -> AskForApproval {
        match self {
            Self::Explicit(policy) | Self::Restored(policy) => policy,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimePolicyOverrideScope {
    All,
    ExplicitOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimePermissionProfileTurnOverride {
    /// Keep the launch definition for directory checks without replaying it on a turn.
    DirectoryGuard,
    Preserve,
    LegacySandbox,
}

impl RuntimePermissionProfileOverride {
    fn from_config(config: &Config) -> Self {
        Self {
            permission_profile: config.permissions.permission_profile().clone(),
            active_permission_profile: config.permissions.active_permission_profile(),
            network: config.permissions.network.clone(),
            turn_override: RuntimePermissionProfileTurnOverride::LegacySandbox,
        }
    }

    fn from_restored_config(config: &Config) -> Self {
        Self {
            turn_override: RuntimePermissionProfileTurnOverride::Preserve,
            ..Self::from_config(config)
        }
    }

    fn matches_config(&self, config: &Config) -> bool {
        self.permission_profile == *config.permissions.permission_profile()
            && self.active_permission_profile == config.permissions.active_permission_profile()
            && self.network == config.permissions.network
    }

    fn turn_permission_profile(&self) -> Option<&PermissionProfile> {
        matches!(
            self.turn_override,
            RuntimePermissionProfileTurnOverride::LegacySandbox
        )
        .then_some(&self.permission_profile)
    }
}

fn active_turn_interrupt_race(error: &TypedRequestError) -> Option<String> {
    let TypedRequestError::Server { method, source } = error else {
        return None;
    };
    if method != "turn/interrupt" {
        return None;
    }
    let mismatch_prefix = "expected active turn id ";
    let mismatch_separator = " but found ";
    Some(
        source
            .message
            .strip_prefix(mismatch_prefix)?
            .split_once(mismatch_separator)?
            .1
            .to_string(),
    )
}

impl App {
    pub fn chatwidget_init_for_forked_or_resumed_thread(
        &self,
        tui: &mut tui::Tui,
        cfg: crate::legacy_core::config::Config,
        initial_user_message: Option<crate::chatwidget::UserMessage>,
    ) -> crate::chatwidget::ChatWidgetInit {
        crate::chatwidget::ChatWidgetInit {
            local_settings: self.local_settings.clone(),
            config: cfg,
            frame_requester: tui.frame_requester(),
            app_event_tx: self.app_event_tx.clone(),
            workspace_command_runner: self.workspace_command_runner.clone(),
            initial_user_message,
            enhanced_keys_supported: self.enhanced_keys_supported,
            has_chatgpt_account: self.chat_widget.has_chatgpt_account(),
            requires_openai_auth: self.chat_widget.requires_openai_auth,
            has_codex_backend_auth: self.chat_widget.has_codex_backend_auth(),
            model_catalog: self.model_catalog.clone(),
            feedback: self.feedback.clone(),
            is_first_run: false,
            status_account_display: self.chat_widget.status_account_display().cloned(),
            initial_plan_type: self.chat_widget.account_plan,
            model: Some(self.chat_widget.current_model().to_string()),
            startup_tooltip_override: None,
            status_line_invalid_items_warned: self.status_line_invalid_items_warned.clone(),
            terminal_title_invalid_items_warned: self.terminal_title_invalid_items_warned.clone(),
            session_telemetry: self.session_telemetry.clone(),
        }
    }

    fn shortcut_guide_owns_input(&self, tui: &tui::Tui) -> bool {
        self.overlay.is_none()
            && self.chat_widget.shortcut_overlay_visible()
            && self.chat_widget.composer_is_empty()
            && !self.workspace_center_owns_input()
            && !self.focused_sidebar_chooser(tui)
            && !(tui.is_owned_screen()
                && (self.backtrack.overlay_preview_active
                    || self.transcript_view.has_active_interaction()
                    || self
                        .transcript_view
                        .owns_interaction_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))))
    }

    fn sync_shortcut_guide_keyboard_mode(&self, tui: &mut tui::Tui) {
        let enabled = self.shortcut_guide_owns_input(tui)
            && self.chat_widget.shortcut_guide_is_keyboard()
            && tui.is_terminal_focused();
        tui.set_shortcut_guide_keyboard_mode(enabled);
    }

    pub(crate) async fn handle_tui_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        mut event: TuiEvent,
    ) -> Result<AppRunControl> {
        #[cfg(unix)]
        if let Some(message) = tui.event_broker.take_suspend_timeout_message() {
            self.chat_widget.add_error_message(message.into());
        }
        if let TuiEvent::Key(key) = &mut event {
            *key = self.resolve_key_layout(tui, *key);
            // Suppress a held chord completion before legacy Vim input splits Alt into Escape.
            if self.chat_widget.consume_view_transition_key_event(*key) {
                return Ok(AppRunControl::Continue);
            }
        }
        if matches!(event, TuiEvent::Draw) && tui::mouse_capture_disabled() {
            self.sidebar_press = None;
            self.chat_widget.end_composer_drag();
            self.chat_widget.rendered_selection.borrow_mut().end_drag();
        }
        match &event {
            // A terminal can report focus between mouse-down and mouse-up.
            TuiEvent::Draw
            | TuiEvent::FocusGained
            | TuiEvent::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Up(_) | MouseEventKind::Moved,
                ..
            }) => {}
            TuiEvent::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Drag(_),
                ..
            }) => {
                if self.sidebar_press.take().is_some() {
                    return Ok(AppRunControl::Continue);
                }
            }
            _ => self.sidebar_press = None,
        }
        self.transcript_view.primary_selection = tui.primary_selection_available();
        self.transcript_view.bidi_layout = tui.terminal.bidi_layout;
        self.transcript_view.agent_links = self
            .side_retention_enabled(tui)
            .then(|| app_server.backend_id());
        let previews = self.document_preview_available(tui, app_server);
        self.transcript_view.document_links = previews && self.chat_widget.has_preview_workspace();
        if let Some(source) = self
            .current_displayed_thread_id()
            .and_then(|id| self.side_conversation_target(id))
            && let Some(peer) = self.view_for_thread_mut(source)
        {
            peer.transcript_view.document_links =
                previews && peer.chat_widget.has_preview_workspace();
        }
        crate::markdown_render::preferences::set_document_links(
            self.transcript_view.document_links,
        );
        let view = self.thread_views.current_mut();
        view.transcript_view
            .sync_patch_approval(view.chat_widget.current_patch_approval());
        // Input for a chooser or the previous prompt must not decide an unseen request.
        let queued_prompt_needs_draw =
            !self.overlay_owns_input() && self.chat_widget.queued_prompt_needs_draw();
        let modal_replaced_sidebar = self.chat_widget.has_active_modal()
            && (self.conversation_frame.panel_area().is_some()
                || self.sidebar().is_some_and(|pane| pane.close.is_some()));
        if (queued_prompt_needs_draw || modal_replaced_sidebar)
            && matches!(
                &event,
                TuiEvent::Key(_) | TuiEvent::Mouse(_) | TuiEvent::Paste(_)
            )
        {
            if let TuiEvent::Key(key) = &event
                && !self.chat_widget.consume_view_transition_key_event(*key)
                && key.kind != KeyEventKind::Release
            {
                self.chat_widget.suppress_current_view_key_until_release(
                    KeyBinding::from_event(*key),
                    Instant::now(),
                    crate::activation_key_guard::ActivationKeySuppression::ViewTransition,
                );
            }
            tui.frame_requester().schedule_frame();
            return Ok(AppRunControl::Continue);
        }
        self.observe_pointer(tui, &event);
        if Box::pin(sidebar_close::handle(self, tui, app_server, &event)).await {
            return Ok(AppRunControl::Continue);
        }
        if self.handle_pane_resize(tui, &event).await {
            return Ok(AppRunControl::Continue);
        }
        if let TuiEvent::Mouse(mouse) = &event
            && (self.key_chord_matcher.is_pending() || self.chat_widget.quick_dial_menu_open())
            && !matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
            && tui.shortcut_hud_contains(*mouse)
        {
            if matches!(mouse.kind, crossterm::event::MouseEventKind::Down(_)) {
                self.cancel_pending_key_chord();
                tui.frame_requester().schedule_frame();
            }
            self.refresh_link_hover(tui)?;
            return Ok(AppRunControl::Continue);
        }
        self.refresh_link_hover(tui)?;
        if self.guard_pending_paste_submission(tui, &event) {
            return Ok(AppRunControl::Continue);
        }
        let modifier_report =
            matches!(&event, TuiEvent::Key(key) if matches!(key.code, KeyCode::Modifier(_)));
        // Defer invalidation for standalone reports the keyboard guide may consume.
        if !modifier_report {
            self.invalidate_right_click_paste(&event);
        }
        self.finish_clipboard(tui, &event);
        // Clipboard reads started by the composer already have a validated target.
        let composer_paste = matches!(event, TuiEvent::Draw);
        let event = self.finish_right_click_paste(tui, event);
        let composer_paste = composer_paste && matches!(&event, TuiEvent::Paste(_));
        if self.startup_protected_input_boundary
            && self.startup_pending_protected_request
            && self.chat_widget.has_active_modal()
            && matches!(
                &event,
                TuiEvent::Key(_) | TuiEvent::Paste(_) | TuiEvent::Mouse(_)
            )
        {
            if modifier_report {
                self.invalidate_right_click_paste(&event);
            }
            self.discard_startup_modal_input(tui)?;
            return Ok(AppRunControl::Continue);
        }
        let guide_owns_input = self.shortcut_guide_owns_input(tui);
        self.sync_shortcut_guide_keyboard_mode(tui);
        if (modifier_report || !matches!(event, TuiEvent::Key(_)) || !guide_owns_input)
            && self
                .chat_widget
                .handle_shortcut_guide_event(&event, guide_owns_input)
        {
            return Ok(AppRunControl::Continue);
        }
        if modifier_report {
            self.invalidate_right_click_paste(&event);
        }
        // A terminal can queue modifier reports before the chord hint disables guide mode.
        if modifier_report && self.key_chord_matcher.is_pending() {
            return Ok(AppRunControl::Continue);
        }
        if matches!(&event, TuiEvent::Key(key) if key.kind != KeyEventKind::Release)
            || matches!(&event, TuiEvent::Paste(text) if !text.is_empty())
            || matches!(&event, TuiEvent::Mouse(mouse) if mouse.kind != crossterm::event::MouseEventKind::Moved)
        {
            self.chat_widget.acknowledge_program_status();
        }
        if self.overlay.is_none()
            && self.chat_widget.dot_reply.is_some()
            && self.chat_widget.no_modal_or_popup_active()
            && !self.transcript_view.has_active_interaction()
            && let TuiEvent::Key(key) = &event
            && key.kind == KeyEventKind::Press
            && key.code == KeyCode::Esc
            && key.modifiers.is_empty()
            && !self.chat_widget.should_handle_vim_insert_escape(*key)
        {
            self.chat_widget.dot_reply = None;
            tui.frame_requester().schedule_frame();
            return Ok(AppRunControl::Continue);
        }
        self.observe_dot_input(tui, &event);
        let idle_draw = matches!(event, TuiEvent::Draw);
        if let TuiEvent::Key(key) = &event {
            self.backtrack.observe_pending_select_exit_key(*key);
        }
        if let TuiEvent::Key(key) = &event
            && let Some(binding) = self.backtrack.select_exit_key
        {
            if binding.parts() == crate::key_hint::KeyBinding::from_event(*key).parts() {
                if key.kind == KeyEventKind::Release
                    || !self.enhanced_keys_supported
                    || !crate::tui::reports_key_releases()
                {
                    self.backtrack.select_exit_key = None;
                }
                return Ok(AppRunControl::Continue);
            }
            self.backtrack.select_exit_key = None;
        }
        if self.continue_passive_link_drag(tui, app_server, &event)?
            || self.handle_divider_event(tui, &event).await?
            || self.handle_rendered_selection_event(tui, &event)?
        {
            return Ok(AppRunControl::Continue);
        }
        // Reserve the advertised retry key before either command center routes list chords.
        if let TuiEvent::Key(key) = &event
            && crate::key_hint::ctrl(KeyCode::Char('r')).is_press(*key)
            && self.overlay.is_none()
            && self.can_retry_reconnect()
            && self.agents_overview_has_focus()
            && !self.key_chord_matcher.is_pending()
            && self.agents_overview.view_state.lock().is_ok_and(|state| {
                state.rename_target.is_none()
                    || !state.input.is_vim_enabled()
                    || state.input.uses_vim_insert_cursor()
            })
        {
            self.retry_reconnect();
            return Ok(AppRunControl::Continue);
        }
        if self.workspace_center_owns_input() {
            match &event {
                TuiEvent::Key(key) => {
                    Box::pin(self.handle_workspace_key(tui, app_server, *key)).await;
                    return Ok(AppRunControl::Continue);
                }
                TuiEvent::Paste(text) if !composer_paste => {
                    self.cancel_pending_key_chord();
                    if let Some(view) = &mut self.agents_overview.workspace.view {
                        view.handle_paste(text.clone());
                    }
                    tui.frame_requester().schedule_frame();
                    return Ok(AppRunControl::Continue);
                }
                _ => {}
            }
        }
        if let TuiEvent::Mouse(mouse) = &event
            && self.handle_workspace_mouse(tui, *mouse)
        {
            return Ok(AppRunControl::Continue);
        }
        if matches!(&event, TuiEvent::Key(_)) && self.copy_composer_selection(tui, &event) {
            return Ok(AppRunControl::Continue);
        }
        if matches!(&event, TuiEvent::Resize(_) | TuiEvent::Resume) {
            self.chat_widget
                .empty_state_animation
                .borrow_mut()
                .invalidate_window_size();
        }
        // Resume arrives after suspension; retain the last painted phase across hidden owners.
        if matches!(&event, TuiEvent::Resume) || !tui.is_owned_screen() || self.overlay.is_some() {
            self.chat_widget
                .empty_state_animation
                .borrow_mut()
                .pause_clock();
        }
        if self.reconnect.offline
            && self.conversation_focus_available(tui)
            && let TuiEvent::Key(key) = &event
            && crate::text_selection::is_copy_key(*key)
            && self.focused_document().is_some_and(|doc| {
                doc.backend == app_server.backend_id() && doc.owns_interaction_key(*key)
            })
        {
            self.cancel_pending_key_chord();
            Box::pin(self.handle_document_input(tui, app_server, &event)).await;
            return Ok(AppRunControl::Continue);
        }
        let transcript_owns_input = match (&event, &self.overlay) {
            (TuiEvent::Key(key), Some(overlay)) => overlay
                .input_transcript()
                .is_some_and(|view| view.owns_interaction_key(*key)),
            (TuiEvent::Key(key), None) => {
                tui.is_owned_screen()
                    && self.chat_widget.no_modal_or_popup_active()
                    && self.transcript_view.owns_interaction_key(*key)
            }
            _ => false,
        };
        if let TuiEvent::Key(key) = &event
            && crate::text_selection::is_copy_key(*key)
            && self.conversation_focus_available(tui)
            && let Some(painted) = self.conversation_frame.side_pane()
            && let Some(current) =
                side_pane::layout(self, tui, tui.terminal.last_known_screen_size.into())
            && current.passive_thread == painted.passive_thread
            // Find can own Ctrl+C even after a drag selected text in the other chat.
            && (!transcript_owns_input
                || (self.transcript_view.is_search_editing()
                    && !self.transcript_view.has_selection_range()
                    && self.view_for_thread(current.passive_thread)
                        .is_some_and(|peer| peer.transcript_view.has_selection_range())))
            && self.handle_passive_transcript_event(tui, app_server, current.passive_thread, &event)
        {
            self.cancel_pending_key_chord();
            return Ok(AppRunControl::Continue);
        }
        if self.reconnect.offline
            && !transcript_owns_input
            && self.chooser_focus() != Some(sidebar::PaneFocus::Sidebar)
            && !self.chat_widget.keymap_contexts().is_warnings()
            && !self
                .chat_widget
                .active_view_accepts_input_when_disconnected()
            && let TuiEvent::Key(key) = &event
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && let KeyCode::Char(character) = key.code
        {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && (character.eq_ignore_ascii_case(&'c')
                    || (character.eq_ignore_ascii_case(&'d')
                        && self.chat_widget.composer_is_empty()
                        && self.chat_widget.no_modal_or_popup_active()))
            {
                if self.chat_widget.consume_view_transition_key_event(*key) {
                    return Ok(AppRunControl::Continue);
                }
                return Ok(AppRunControl::Exit(ExitReason::UserRequested));
            }
            if crate::key_hint::ctrl(KeyCode::Char('r')).is_press(*key)
                && self.overlay.is_none()
                && self.can_retry_reconnect()
                && !self.key_chord_matcher.is_pending()
                && self.chat_widget.accepts_reconnect_shortcut()
                && !self
                    .chat_widget
                    .active_view_is(agents_overview::AGENTS_OVERVIEW_VIEW_ID)
            {
                self.retry_reconnect();
                return Ok(AppRunControl::Continue);
            }
        }
        let screen_size = tui.screen_size_for_event(&event)?;
        let draws_history = matches!(
            event,
            TuiEvent::Draw | TuiEvent::Resume | TuiEvent::Resize(_) | TuiEvent::FocusGained
        );
        if draws_history && self.model_preview_load.is_none() {
            self.model_preview_load =
                self.start_queued_model_document(tui, app_server, screen_size.width);
        }
        // Reflow and paint must agree on width. Final inserts still use the last
        // painted width until consolidation completes. Offline sessions drop those events.
        let defer_inline_draw = draws_history
            && self.overlay.is_none()
            && !self.reconnect.offline
            && !tui.is_owned_screen()
            && self.chat_widget.has_pending_stream_consolidation()
            && !self.chat_widget.has_active_modal();
        if draws_history {
            self.expire_pending_key_chord(tui);
            if !defer_inline_draw {
                self.handle_draw_pre_render(tui, screen_size)?;
            }
        }

        let dismiss_chord = match &event {
            TuiEvent::Paste(_) | TuiEvent::FocusLost => true,
            TuiEvent::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Moved => false,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.key_chord_matcher.workspace_leader().is_none()
                }
                _ => true,
            },
            _ => false,
        };
        if dismiss_chord {
            self.cancel_pending_key_chord();
        }
        if matches!(&event, TuiEvent::FocusLost)
            || matches!(&event, TuiEvent::Mouse(mouse) if mouse.kind != crossterm::event::MouseEventKind::Moved)
        {
            self.chat_widget.interrupt_config_editor_transition();
        }

        if self.handle_dot_panel_pointer(tui, &event) {
            return Ok(AppRunControl::Continue);
        }
        if let TuiEvent::Key(key) = &event
            && self.chat_widget.dot_room.is_some()
            && self.chat_widget.no_modal_or_popup_active()
            && self.is_side_toggle(*key)
            && (self.transcript_view.has_dot_focus()
                || matches!(&self.overlay, Some(Overlay::Transcript(o)) if o.is_dot_exchange() || o.is_select_mode()))
            // The Dot switch yields only when the chord can actually hide a pane.
            && !matches!(self.key_chord_matcher.clone().advance(
                *key, &self.keymap.chords, self.key_chord_contexts(tui),
            ), crate::keymap::KeyChordMatch::Completed(action)
                if self.keymap.app.hide_all_sidebars.is_pressed(action) && self.can_hide_all_sidebars())
        {
            self.cancel_pending_key_chord();
            if matches!(&self.overlay, Some(Overlay::Transcript(o)) if o.is_dot_exchange()) {
                self.close_transcript_overlay(tui);
            }
            if let Some(Overlay::Transcript(overlay)) = &mut self.overlay {
                let bookmark = overlay.bookmark();
                self.close_transcript_overlay(tui);
                self.transcript_view.restore_bookmark(bookmark);
            }
            self.handle_shared_app_keymap_action(tui, app_server, *key)
                .await;
            return Ok(AppRunControl::Continue);
        }
        let view = self.thread_views.current_mut();
        if self.overlay.is_none()
            && view
                .chat_widget
                .handle_warning_event(&event, &view.transcript_cells)
        {
            self.cancel_primed_browsing_for_event(&event);
            return Ok(AppRunControl::Continue);
        }

        if let TuiEvent::Key(key) = &event
            && self.cancel_dot_open(tui, app_server, key).await
        {
            tui.frame_requester().schedule_frame();
            return Ok(AppRunControl::Continue);
        }
        let mut event = if let TuiEvent::Key(mut key_event) = event {
            let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
            if self.should_recover_vim_insert_escape(tui, key_event)
                && !(tui.is_owned_screen()
                    && crate::transcript_view::JumpTarget::from_key(key_event).is_some())
            {
                // A held Alt motion is one physical key, not Escape followed by a command.
                if self
                    .chat_widget
                    .consume_view_transition_key_event(key_event)
                {
                    return Ok(AppRunControl::Continue);
                }
                // Restore both strokes before chords or global shortcuts can consume them.
                if let Some(escape) = self.route_key_chord_event(tui, escape) {
                    self.handle_key_event(tui, app_server, escape).await;
                }
                key_event.modifiers.remove(KeyModifiers::ALT);
            }

            let Some(key_event) = self.route_key_chord_event(tui, key_event) else {
                return Ok(AppRunControl::Continue);
            };
            let guide_owns_routed_input = self.shortcut_guide_owns_input(tui);
            if guide_owns_input
                && self.routed_key_activation.is_none()
                && self
                    .chat_widget
                    .handle_shortcut_guide_event(&TuiEvent::Key(key_event), guide_owns_routed_input)
            {
                self.sync_shortcut_guide_keyboard_mode(tui);
                return Ok(AppRunControl::Continue);
            }
            TuiEvent::Key(key_event)
        } else {
            event
        };

        if let TuiEvent::Key(key) = &event
            && self.handle_side_focus_key(tui, app_server, *key).await
        {
            return Ok(AppRunControl::Continue);
        }
        if !composer_paste && Box::pin(self.handle_sidebar_input(tui, app_server, &event)).await {
            return Ok(AppRunControl::Continue);
        }
        if let TuiEvent::Mouse(press) = &event
            && press.kind == MouseEventKind::Down(MouseButton::Left)
            && self.conversation_focus_available(tui)
            && let Some(painted) = self.conversation_frame.side_pane()
            && painted.passive.contains((press.column, press.row).into())
        {
            // A hidden, resized or replaced pane can still be in the last painted frame.
            let size = tui.prepare_draw_size()?;
            if let Some(current) = side_pane::layout(self, tui, size.into())
                && current.passive_thread == painted.passive_thread
                && let Some(peer) = self.current_displayed_thread_id()
                && painted.passive.union(painted.focused) == self.workspace_chat_area(size.into())
            {
                let painted_area = painted.passive;
                if self.transcript_link_at(*press).is_some() {
                    if press.modifiers.is_empty() {
                        self.passive_link_drag = Some((current.passive_thread, painted_area));
                    }
                    self.handle_passive_transcript_event(
                        tui,
                        app_server,
                        current.passive_thread,
                        &event,
                    );
                    return Ok(AppRunControl::Continue);
                }
                if self.reconnect.offline {
                    return Ok(AppRunControl::Continue);
                }
                let draft_cursor = self
                    .view_for_thread(current.passive_thread)
                    .and_then(|peer| {
                        let (_, textarea) = peer.chat_widget.side_draft();
                        textarea.preview_cursor_at(*press)
                    });
                if let Err(err) = self.toggle_side_conversation(tui, app_server).await {
                    self.chat_widget.add_error_message(err.to_string());
                } else if self.current_displayed_thread_id() == Some(current.passive_thread) {
                    self.app_event_tx.send(AppEvent::SidePanePressAfterReplay {
                        peer,
                        draft_cursor,
                        thread_id: current.passive_thread,
                        area: painted_area,
                        press: *press,
                    });
                }
            }
            return Ok(AppRunControl::Continue);
        }
        self.cancel_primed_browsing_for_event(&event);
        // Route against the last presented frame, before transcript input can redraw it.
        if matches!(event, TuiEvent::Key(_) | TuiEvent::Mouse(_))
            && self.try_model_welcome(tui, app_server, &event).await
        {
            return Ok(AppRunControl::Continue);
        }
        // Transcript interactions consume otherwise-unhandled keys; let enabled voice controls
        // reach App.
        if !matches!(&event, TuiEvent::Key(key)
            if self.voice_toggle_pressed(*key)
                && (!self.transcript_view.owns_interaction_key(*key)
                    || self.transcript_view.is_select_mode()))
            && !composer_paste
            && self.handle_owned_transcript_event(tui, app_server, &event)?
        {
            return Ok(AppRunControl::Continue);
        }
        // Leave browsing before unhandled editing input reaches shortcuts or offline input.
        // Offline Enter cannot confirm a rewind and leaves the preview available to read.
        if tui.is_owned_screen()
            && self.overlay.is_none()
            && self.backtrack.overlay_preview_active
            && (matches!(&event, TuiEvent::Key(key)
                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                    && !(self.reconnect.offline && key.code == KeyCode::Enter))
                || matches!(&event, TuiEvent::Paste(text) if !text.is_empty()))
        {
            self.cancel_transcript_browsing(tui);
            // The first lookup used browsing contexts; retry after restoring composer contexts.
            // Completed chords already identify an action and must not be matched again.
            if let TuiEvent::Key(key) = event
                && !crate::keymap::is_dispatch_token_event(key)
            {
                let Some(key) = self.route_key_chord_event(tui, key) else {
                    return Ok(AppRunControl::Continue);
                };
                event = TuiEvent::Key(key);
            }
        }
        if let TuiEvent::Key(key_event) = &event
            && self.handle_voice_toggle_key(tui, *key_event).await
        {
            return Ok(AppRunControl::Continue);
        }
        if let TuiEvent::Key(key_event) = &event
            && key_event.kind == KeyEventKind::Press
            && !self.chat_widget.cloud_connection_pending()
            && self
                .active_keymap_contexts()
                .contains(crate::keymap::KeymapContext::Voice)
            && self.keymap.chat.toggle_voice_mute.is_pressed(*key_event)
        {
            if !self.chat_widget.handle_startup_submission_key(*key_event) {
                self.control_voice(crate::app_event::VoiceControl::Mute)
                    .await;
            }
            return Ok(AppRunControl::Continue);
        }
        if self.reconnect.offline
            && !self.chat_widget.keymap_contexts().is_warnings()
            && !matches!(&self.overlay, Some(Overlay::Transcript(_)))
            && let TuiEvent::Key(key) = &event
            && !(self.overlay.is_none()
                && self.chat_widget.no_modal_or_popup_active()
                && self.keymap.app.open_warnings.is_pressed(*key))
        {
            if self.overlay.is_none()
                && self.chat_widget.no_modal_or_popup_active()
                && ((self.chat_widget.is_read_only_view()
                    && crate::key_hint::plain(KeyCode::Esc).is_press(*key))
                    || self
                        .chat_widget
                        .blocked_thread_command_center_key_pressed(*key))
            {
                self.open_agents_overview_from_key(
                    app_server,
                    crate::key_hint::KeyBinding::from_event(*key),
                );
            } else if self
                .chat_widget
                .active_view_accepts_input_when_disconnected()
                || (self.reconnect.presentation == reconnect::ReconnectPresentation::Overview
                    && self
                        .chat_widget
                        .active_view_is(agents_overview::AGENTS_OVERVIEW_VIEW_ID))
            {
                let activation_key = self.routed_key_activation.take();
                self.chat_widget
                    .handle_disconnected_view_key(*key, activation_key);
                if self.overview_selected_index().is_none() {
                    self.leave_reconnect_overview();
                }
            } else {
                self.leave_reconnect_overview();
                self.chat_widget
                    .handle_restricted_key(*key, RestrictedInputMode::Disconnected);
            }
            return Ok(AppRunControl::Continue);
        }

        match &event {
            TuiEvent::FocusLost => {
                app_server.focused_conversation = None;
                self.chat_widget
                    .set_sparkle_terminal_focus(/*focused*/ false);
                let now = Instant::now();
                let thread_id = self.current_displayed_thread_id();

                self.recap.note_focus_lost(now);

                if let Some(thread_id) = thread_id {
                    self.schedule_recap_check(thread_id, now);
                }
            }
            TuiEvent::FocusGained => {
                self.recap.note_focus_gained();
            }
            _ => {}
        }

        if defer_inline_draw {
            tui.defer_screen_size(screen_size);
            tui.frame_requester().schedule_frame();
            return Ok(AppRunControl::Continue);
        }
        if draws_history
            && self.chat_widget.dot_room.is_some()
            && matches!(self.overlay, Some(Overlay::Transcript(_)))
        {
            self.prepare_frame_images(tui);
            let protocol = self.preview_image_protocol(tui);
            if let Some(Overlay::Transcript(reader)) = &mut self.overlay {
                reader.dot_view().image_protocol = protocol;
                reader.dot_view().cell_size = self.thread_views.current().transcript_view.cell_size;
            }
        }
        let dot_draft = (self.chat_widget.dot_room.is_some()
            && !self.overlay_owns_input()
            && tui.is_terminal_focused()
            && self.chat_widget.no_modal_or_popup_active()
            && (matches!(event, TuiEvent::Key(_) | TuiEvent::Paste(_))
                || (idle_draw && self.chat_widget.is_in_paste_burst())))
        .then(|| self.chat_widget.composer_text_with_pending());
        if self.overlay_owns_input() {
            let _ = self
                .handle_backtrack_overlay_event(tui, app_server, event)
                .await?;
        } else {
            match event {
                TuiEvent::Key(key)
                    if self.leave_dot_composer(key) || self.handle_dot_reaction_key(tui, key) =>
                {
                    tui.frame_requester().schedule_frame();
                }
                TuiEvent::Mouse(mouse) if self.dot_composer_focused() => {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) {
                        self.handle_backtrack_overlay_event(tui, app_server, event)
                            .await?;
                    }
                }
                TuiEvent::Key(key_event) => {
                    let overview_id = agents_overview::AGENTS_OVERVIEW_VIEW_ID;
                    let overview_was_open = self
                        .chat_widget
                        .selected_index_for_present_view(overview_id)
                        .is_some();
                    self.handle_key_event(tui, app_server, key_event).await;
                    self.sync_shortcut_guide_keyboard_mode(tui);
                    if overview_was_open
                        && self
                            .chat_widget
                            .selected_index_for_present_view(overview_id)
                            .is_none()
                    {
                        self.cancel_cloud_inventory_refresh(app_server).await;
                    }
                }
                TuiEvent::Paste(pasted) => {
                    // Pasted text may contain CRLF pairs or bare CRs (e.g., from iTerm2),
                    // but tui-textarea expects LF. Normalize CRLF pairs before bare CRs so
                    // each pasted line break becomes one LF and existing LFs stay unchanged.
                    // [tui-textarea]: https://github.com/rhysd/tui-textarea/blob/4d18622eeac13b309e0ff6a55a46ac6706da68cf/src/textarea.rs#L782-L783
                    // [iTerm2]: https://github.com/gnachman/iTerm2/blob/5d0c0d9f68523cbd0494dad5422998964a2ecd8d/sources/iTermPasteHelper.m#L206-L216
                    let pasted = pasted.replace("\r\n", "\n").replace('\r', "\n");
                    if self.backtrack.primed && !pasted.is_empty() {
                        if self.backtrack.overlay_preview_active {
                            self.cancel_transcript_browsing(tui);
                        } else {
                            self.reset_backtrack_state();
                        }
                    }
                    let restrict_disconnected_input = self.reconnect.offline
                        && !self.chat_widget.keymap_contexts().is_warnings()
                        && self.reconnect.presentation
                            != reconnect::ReconnectPresentation::Overview
                        && !self
                            .chat_widget
                            .active_view_accepts_input_when_disconnected();
                    self.chat_widget.handle_paste(pasted);
                    if restrict_disconnected_input {
                        self.chat_widget.handle_restricted_key(
                            KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
                            RestrictedInputMode::Disconnected,
                        );
                    }
                    self.sync_shortcut_guide_keyboard_mode(tui);
                }
                TuiEvent::Draw | TuiEvent::Resume | TuiEvent::Resize(_) | TuiEvent::FocusGained => {
                    if self.backtrack_render_pending && !tui.is_owned_screen() {
                        self.rebuild_transcript_after_backtrack(tui, screen_size.into())?;
                        self.backtrack_render_pending = false;
                    }
                    self.chat_widget.maybe_post_pending_notification(tui);
                    if self
                        .chat_widget
                        .handle_paste_burst_tick(tui.frame_requester())
                    {
                        if let Some(previous) = dot_draft {
                            self.dot_draft_edited(&previous, tui);
                        }
                        // Paint only. Defer modals and editor handoff until the key is committed.
                        // Keep the Windows console idle until classification. Painting between a
                        // pasted first letter and Enter can cause premature submission in conhost.
                        if !cfg!(windows) && idle_draw && self.chat_widget.prepare_typing_preview()
                        {
                            let area = self.render_chat_widget_frame(tui, screen_size)?;
                            self.draw_pet_images(tui, screen_size, area)?;
                            self.chat_widget.finish_typing_preview();
                        } else {
                            tui.defer_screen_size(screen_size);
                        }
                        return Ok(AppRunControl::Continue);
                    }
                    // Allow widgets to process any pending timers before rendering.
                    let had_active_modal = self.chat_widget.has_active_modal();
                    if let Some(owner) = self.background_voice.as_mut() {
                        owner.refresh_realtime_microphone_level();
                    }
                    self.chat_widget.pre_draw_tick();
                    self.preload_cloud_overview_thread(tui.frame_requester());
                    self.refresh_agents_overview_usage(app_server, tui.frame_requester());
                    // A delayed prompt can also replace the picker during pre_draw_tick.
                    let drain_input =
                        queued_prompt_needs_draw || self.chat_widget.queued_prompt_needs_draw();
                    let protect_modal = self.chat_widget.has_active_modal();
                    // Keep fresh typing once the composer is visible. A replacement
                    // prompt must also discard input buffered while it was painted.
                    if drain_input && !protect_modal {
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                        if self.pending_input_drain.is_some() {
                            tui.defer_screen_size(screen_size);
                            tui.frame_requester().schedule_frame();
                            return Ok(AppRunControl::Continue);
                        }
                    }
                    let rendered_area =
                        self.render_chat_frame(tui, screen_size, /*preserve_pet*/ true)?;
                    if drain_input && protect_modal {
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    }
                    if tui.is_owned_screen()
                        && (!app_server.pages_on_demand(self.chat_widget.thread_id())
                            || self.browsing_needs_history()
                            || self.transcript_view.has_active_interaction())
                        && self.transcript_view.history
                            != crate::pager_overlay::TranscriptHistoryState::Failed
                    {
                        self.request_owned_history(tui, app_server);
                    }
                    if !had_active_modal
                        && self.chat_widget.has_active_modal()
                        && self.startup_protected_input_boundary
                    {
                        self.discard_startup_modal_input(tui)?;
                    }
                    self.draw_pet_images(tui, screen_size, rendered_area)?;
                    if self.chat_widget.external_editor_state() == ExternalEditorState::Requested {
                        self.chat_widget
                            .set_external_editor_state(ExternalEditorState::Active);
                        self.app_event_tx.send(AppEvent::LaunchExternalEditor);
                    }
                }
                TuiEvent::Mouse(mouse) => {
                    self.start_right_click_paste(tui, mouse, ClipboardPasteContext::Composer);
                }
                TuiEvent::FocusLost => {}
            }
        }
        if let Some(previous) = dot_draft {
            self.dot_draft_edited(&previous, tui);
        }
        if draws_history {
            self.request_dot_previews(tui);
        }
        if idle_draw {
            self.acknowledge_visible_dot(tui);
        }
        if draws_history {
            let frozen = self.chat_widget.is_external_writer_view();
            let visible = self.current_displayed_thread_id().filter(|&id| {
                tui.is_terminal_focused()
                    && !self.conversation_frame.panel_covers_transcript()
                    && !self.conversation_area(screen_size.into()).is_empty()
                    && matches!(self.overlay, None | Some(Overlay::Transcript(_)))
                    && self.chat_widget.no_modal_or_popup_active()
                    && self.initial_history_replay_buffer.is_none()
                    && (!self.thread_unavailable(id) || frozen)
            });
            let previous = std::mem::replace(&mut app_server.focused_conversation, visible);
            if previous != visible {
                app_server.attempted_revision = None;
            }
            // Opening a full view counts immediately. Within the same view a new result's
            // receipt can arrive just before the terminal event that finishes rendering it.
            if let Some(id) = visible
                && (previous != visible || !self.chat_widget.is_agent_turn_running())
                && let Some(revision) = app_server.viewed_revision(id, frozen)
            {
                // A read-only snapshot does not subscribe to receipt notifications.
                let refresh = frozen.then(|| {
                    (
                        self.app_event_tx.clone(),
                        AppEvent::RefreshViewedThread {
                            backend_id: app_server.backend_id(),
                            thread_id: id,
                            revision: revision.clone(),
                        },
                    )
                });
                let update = app_server.acknowledge_read(id, revision);
                tokio::spawn(async move {
                    if let Err(error) = update.await {
                        tracing::warn!(%id, %error, "Could not acknowledge viewed conversation");
                    } else if let Some((tx, event)) = refresh {
                        tx.send(event);
                    }
                });
            }
        }
        // Both transcript owners must consume completions before automatic work advances.
        if idle_draw {
            self.cancel_hidden_sidebar_primary(tui);
            tui.clipboard.advance(tui.frame_requester());
        }
        Ok(AppRunControl::Continue)
    }

    pub(super) fn show_shutdown_feedback(&mut self, tui: &mut tui::Tui) -> Result<()> {
        self.disable_ambient_pet_before_shutdown(tui)?;
        self.chat_widget.show_shutdown_in_progress();
        let screen_size = tui.prepare_draw_size()?;
        self.handle_draw_pre_render(tui, screen_size)?;
        self.chat_widget.pre_draw_tick();
        self.render_chat_widget_frame(tui, screen_size)?;
        Ok(())
    }

    fn preview_image_protocol(&self, tui: &tui::Tui) -> Option<crate::pets::ImageProtocol> {
        match tui.probed_kitty_graphics {
            Some(true) => Some(crate::pets::ImageProtocol::Kitty),
            Some(false) => None,
            None => self.chat_widget.pet_image_support().protocol(),
        }
    }

    fn prepare_frame_images(&mut self, tui: &tui::Tui) -> Option<crate::pets::ImageProtocol> {
        let protocol = self.preview_image_protocol(tui);
        let cell_size = protocol.and_then(|_| crate::tui::image_cells::terminal_cell_size());
        self.transcript_view.cell_size = cell_size;
        let protocol = protocol.filter(|_| {
            !self.app_server_target.uses_remote_workspace()
                && crate::projectless::has_only_local_environments(&self.environment_manager)
        });
        self.chat_widget
            .prepare_composer_images(protocol, cell_size, &tui.frame_requester());
        protocol
    }

    fn render_chat_widget_frame(&mut self, tui: &mut tui::Tui, screen_size: Size) -> Result<Rect> {
        self.render_chat_frame(tui, screen_size, /*preserve_pet*/ false)
    }

    fn render_chat_frame(
        &mut self,
        tui: &mut tui::Tui,
        screen_size: Size,
        preserve_pet: bool,
    ) -> Result<Rect> {
        self.chat_widget.begin_prompt_draw();
        self.chat_widget.bidi_layout = tui.terminal.bidi_layout;
        self.chat_widget
            .set_sparkle_terminal_focus(tui.is_terminal_focused());
        if self.chat_widget.dot_room.is_some() {
            self.sync_dot_footer();
        }
        if self.dot_overlay_has_input_view() && !tui.is_owned_screen() {
            return self.render_owned_frame(tui, screen_size, preserve_pet);
        }
        if tui.is_owned_screen() {
            return self.render_owned_frame(tui, screen_size, preserve_pet);
        }
        self.agents_overview.view().rendered_threads.clear();
        self.prepare_frame_images(tui);
        self.chat_widget
            .empty_state_animation
            .borrow_mut()
            .pause_clock();
        self.sync_warnings();
        let dashboard_visible = self.agents_overview_present();
        let dashboard_was_visible = std::mem::replace(
            &mut self.agents_overview.rendered_full_screen,
            dashboard_visible,
        );
        let width = self.inline_backdrop_width(screen_size.width);
        // Full-height inline overlays scroll history off screen without a terminal resize.
        // Rebuild it once when returning to a content-height chat viewport.
        let restoring_inline_viewport = !tui.is_alt_screen_active()
            && tui.terminal.viewport_area.height == screen_size.height
            && self.with_chat_widget_frame(screen_size.width, width, |height, _, _| height)
                < screen_size.height;
        if !dashboard_visible && (dashboard_was_visible || restoring_inline_viewport) {
            self.schedule_immediate_resize_reflow(tui);
            self.maybe_run_resize_reflow(tui, screen_size)?;
        }
        let hud = self.workspace_hud(tui, screen_size.into());
        self.chat_widget.begin_steer_hint_draw();
        let mut rendered_area = Rect::default();
        let mut welcome = None;
        let viewport = screen_size.width;
        self.with_chat_widget_frame(viewport, width, |height, chat_widget, hint| {
            let desired_height = if dashboard_visible {
                screen_size.height
            } else {
                height
            };
            tui.draw_with_resize_reflow(desired_height, screen_size, hud, |frame| {
                let area = Rect {
                    width: frame.area().width.min(width),
                    ..frame.area()
                };
                rendered_area = area;
                let widget_area = frame.area();
                chat_widget.render(widget_area, frame.buffer);
                if let Some((offer, gap)) = hint {
                    let mut row = gap.area.get();
                    row.width = row.width.min(self.chat_widget.history_wrap_width(width));
                    welcome = offer.render_inline(row, frame.buffer);
                }
                if let Some(previews) = &self.chat_widget.composer_images {
                    frame.image_placements = previews.placements.take();
                }
                self.chat_widget.note_rendered_width(area.width);
                if let Some((x, y)) = chat_widget.cursor_pos(widget_area) {
                    frame.set_cursor_style(chat_widget.cursor_style(widget_area));
                    frame.set_cursor_position((x, y));
                } else {
                    self.chat_widget.park_approval_cursor(frame, area);
                }
            })
        })?;
        self.present_model_welcome(welcome);
        self.chat_widget.finish_steer_hint_draw();
        Ok(rendered_area)
    }

    fn inline_backdrop_width(&self, viewport_width: u16) -> u16 {
        if self.agents_overview_present() {
            viewport_width
        } else {
            self.local_settings.conversation_width(viewport_width)
        }
    }

    fn with_chat_widget_frame<T>(
        &self,
        viewport_width: u16,
        width: u16,
        render: impl FnOnce(
            u16,
            &dyn Renderable,
            Option<(model_welcome::Offer, &crate::bottom_pane::ComposerGap)>,
        ) -> T,
    ) -> T {
        let footer = self.scrollback_cycle_footer(width);
        let hint_width = usize::from(self.chat_widget.history_wrap_width(width));
        let offer = self
            .model_offer(/*fresh*/ None, /*owned*/ false)
            .filter(|offer| footer.is_none() && offer.compact_hint().width() + 2 <= hint_width);
        let gap = crate::bottom_pane::ComposerGap {
            needs_separator: true,
            ..Default::default()
        };
        let options = match &footer {
            Some(footer) => crate::bottom_pane::ComposerRenderOptions {
                footer: Some(footer),
                command_popup_placement: crate::bottom_pane::CommandPopupPlacement::Hidden,
                ..Default::default()
            },
            None => crate::bottom_pane::ComposerRenderOptions {
                composer_gap: offer.as_ref().map(|_| &gap),
                ..Default::default()
            },
        };
        let chat_widget = self
            .chat_widget
            .as_renderable_with_options(options, viewport_width.saturating_sub(width));
        render(
            chat_widget.desired_height(viewport_width),
            &chat_widget,
            offer.map(|offer| (offer, &gap)),
        )
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Err(err) = self.chat_widget.clear_managed_terminal_title() {
            tracing::debug!(error = %err, "failed to clear terminal title on app drop");
        }
    }
}

pub(crate) mod terminal_resume;
#[cfg(test)]
pub(super) mod test_support;
#[cfg(test)]
mod tests;
