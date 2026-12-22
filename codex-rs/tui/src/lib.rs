// Forbid accidental stdout/stderr writes in the *library* portion of the TUI.
// The standalone `codex-tui` binary prints a short help message before the
// alternate‑screen mode starts; that file opts‑out locally via `allow`.
#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![deny(clippy::disallowed_methods)]
use crate::legacy_core::config::Config;
use crate::legacy_core::config::ConfigBuilder;
use crate::legacy_core::config::ConfigOverrides;
use crate::legacy_core::config::ConfigTomlLoadResult;
use crate::legacy_core::config::bootstrap_auth_config;
use crate::legacy_core::config::edit::ConfigEdit;
use crate::legacy_core::config::edit::ConfigEditsBuilder;
use crate::legacy_core::config::load_config_toml_with_layer_stack;
#[cfg(test)]
use crate::legacy_core::config::resolve_bootstrap_http_client_factory;
use crate::legacy_core::config::resolve_oss_provider;
use crate::legacy_core::config::resolve_profile_v2_config_path;
use crate::local_settings::LocalSettings;
use crate::onboarding::check_gov_cloud;
use crate::session_resume::ResolveCwdOutcome;
use crate::session_resume::ResumeCwdContext;
use crate::session_resume::effective_resume_cwd_mode;
use crate::session_resume::read_session_cwd;
use crate::session_resume::resolve_cwd_for_resume_or_fork;
use additional_dirs::add_dir_warning_message;
use app::App;
pub use app::AppExitInfo;
pub use app::DisconnectInfo;
pub use app::ExitReason;
pub use app::ResumableThread;
use app_server_session::AppServerSession;
use app_server_session::ThreadParamsMode;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
use codex_app_server_client::EmbeddedStorage;
use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_client::InProcessClientStartArgs;
pub use codex_app_server_client::LocalStateDbStartupError;
use codex_app_server_client::RemoteAppServerClient;
use codex_app_server_client::RemoteAppServerConnectArgs;
pub use codex_app_server_client::RemoteAppServerEndpoint;
use codex_app_server_client::TypedRequestError;
use codex_app_server_client::cloud_backend;
pub use codex_app_server_client::resolve_remote_addr;
pub use codex_app_server_client::resolve_remote_endpoint;
use codex_app_server_protocol::Account as AppServerAccount;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ConfigWarningNotification;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::Thread as AppServerThread;
use codex_app_server_protocol::ThreadListCwdFilter;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadSortKey as AppServerThreadSortKey;
use codex_app_server_protocol::ThreadSourceKind;
use codex_cloud_config::managed_config_bundle_loader_for_storage;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLoadError;
use codex_config::LoaderOverrides;
use codex_config::format_config_error_with_source;
use codex_config::types::ResumeCwdMode;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimeOptions;
use codex_features::Feature;
use codex_login::AuthConfig;
use codex_login::default_client::originator;
use codex_login::default_client::set_default_client_residency_requirement;
use codex_login::enforce_login_restrictions;
use codex_login::is_workload_identity_selected;
use codex_protocol::ThreadId;
use codex_protocol::auth::AuthMode;
use codex_protocol::config_types::AltScreenMode;
use codex_protocol::config_types::ForcedLoginMethod;
use codex_protocol::config_types::SandboxMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_existing_preserving_symlinks;
use codex_utils_home_dir::find_codex_home;
use codex_utils_oss::ensure_oss_provider_ready;
use codex_utils_oss::get_default_model_for_oss_provider;
use color_eyre::eyre::WrapErr;
use crossterm::SynchronizedUpdate;
use cwd_prompt::CwdPromptAction;
pub use daemon_startup::uses_wsl_drvfs;
pub use session_archive_commands::DeleteConfirmation;
pub use session_archive_commands::SessionArchiveAction;
pub use session_archive_commands::SessionArchiveCommandOptions;
pub use session_archive_commands::run_session_archive_command;
pub use session_queue_commands::run_session_queue_command;
use std::fs::OpenOptions;
use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
pub use token_usage::TokenUsage;
use tracing::error;
use tracing::warn;
use tracing_appender::non_blocking;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

pub(crate) use codex_app_server_client::legacy_core;

pub(crate) use worktree_startup::ManagedTuiWorktree;

mod activation_key_guard;
mod additional_dirs;
mod analytics;
mod app;
mod app_backtrack;
mod app_command;
mod app_event;
mod app_event_sender;
mod app_info;
mod app_server_approval_conversions;
mod app_server_connection;
mod app_server_session;
mod approval_events;
mod async_question_reply;
mod backend_banners;
mod backend_id;
mod bottom_pane;
mod branch_summary;
mod chatwidget;
mod cli;
mod clipboard_copy;
mod clipboard_html;
mod clipboard_paste;
mod clock_format;
mod collaboration_modes;
mod color;
mod command_output;
mod config_panel;
mod config_update;
mod copy_input_guard;
pub(crate) mod custom_terminal;
mod daybreak;
mod device_login;
mod experimental_features;
mod image_decode;
mod markdown_copy;
mod permission_discovery;
mod pets;
mod reactive;
mod realtime_call;
mod security_setup;
mod worktree_browser;
pub use custom_terminal::Terminal;
mod assistant_directives;
mod attachment_files;
mod auto_review_denials;
mod cwd_prompt;
mod debug_config;
mod diff_render;
mod dot;
mod dynamic_tools;
mod dynamic_tools_mcp;
mod empty_state_animation;
mod exec_cell;
mod exec_command;
mod external_agent_config_migration;
mod external_editor;
mod file_search;
mod get_git_diff;
mod git_action_directives;
mod goal_display;
mod goal_files;
mod history_cell;
mod hooks_rpc;
mod ide_context;
mod inline_visualization;
pub(crate) mod insert_history;
mod managed_worktree_tool_specs;
mod managed_worktree_tools;
mod terminal_program_status;
use app::terminal_resume;
pub use insert_history::insert_history_lines;
mod footer_hint;
mod key_hint;
mod keymap;
mod keymap_setup;
mod line_truncation;
pub(crate) mod live_wrap;
mod local_settings;
mod rendered_selection;
pub use live_wrap::RowBuilder;
mod local_chatgpt_auth;
mod managed_new_thread_defaults;
mod markdown;
mod markdown_render;
mod markdown_stream;
mod markdown_text_merge;
mod mention_codec;
mod model_catalog;
mod model_migration;
mod motion;
mod multi_agents;
mod named_session_lookup;
mod notifications;
#[cfg(any(not(debug_assertions), test))]
mod npm_registry;
pub(crate) mod onboarding;
mod open_in_codex;
mod oss_selection;
mod pager_overlay;
mod projectless;
mod render;
mod resume_permissions;
mod resume_picker;
mod screen_reader;
mod service_tier_resolution;
mod session_archive_commands;
mod session_lock;
mod session_logs;
mod session_queue_commands;
mod session_resume;
mod session_start;
mod session_state;
mod shortcut_help;
mod sidebar_chooser;
mod sidebar_file;
mod sidebar_image;
mod sidebar_tab_strip;
mod skills_helpers;
mod slash_command;
mod slash_command_settings;
mod startup_draft;
mod startup_hooks_review;
mod startup_orchestration;
mod startup_preflight;
mod startup_presentation;
mod startup_recovery;
mod status;
mod status_indicator_widget;
mod statusline_metrics;
mod statusline_provider;
mod streaming;
mod style;
mod subscription;
mod system_motion;
mod system_sleep;
mod task_mentions;
mod temporary_structured_request;
mod terminal_capabilities;
pub use terminal_capabilities::interactive_terminal_warning;
pub use terminal_capabilities::stdout_supports_color;
mod terminal_hyperlinks;
mod terminal_palette;
use terminal_capabilities::terminal_probe;
mod terminal_size_telemetry;
mod terminal_title;
mod terminal_visualization_instructions;
mod text_formatting;
mod text_selection;
mod theme_picker;
mod thread_color;
mod thread_label;
mod thread_links;
mod thread_transcript;
mod token_usage;
mod tool_output;
mod tooltips;
mod transcript_image;
mod transcript_mode;
mod transcript_reflow;
mod transcript_view;
mod tui;
#[cfg(test)]
mod turn_end_questions;
mod turn_tip;
mod ui_consts;
mod ui_tree;
mod unarchive_prompt;
pub(crate) mod update_action;
mod worktree_startup;
pub use update_action::DaemonUpdateSource;
pub use update_action::UpdateAction;
#[cfg(not(debug_assertions))]
pub use update_action::get_update_action;
mod gateway_organization_notice;
mod update_prompt;
mod update_versions;
mod updates;
#[cfg(any(not(debug_assertions), test))]
mod updates_cache;
mod user_prompt;
mod version;
mod vim_search;
mod width;
mod windows_sandbox;
mod workspace_command;
mod workspace_messages;

mod wrapping;

mod table_detect;

use crate::onboarding::onboarding_screen::OnboardingScreenArgs;
use crate::onboarding::onboarding_screen::run_gov_cloud_guidance;
use crate::onboarding::onboarding_screen::run_onboarding_app;
use crate::startup_hooks_review::StartupHooksReviewOutcome;
use crate::startup_hooks_review::load_startup_hooks_review_entry;
use crate::startup_hooks_review::maybe_run_startup_hooks_review;
use crate::tui::Tui;
pub use cli::Cli;
pub use cli::InitialApprovalPreset;
use codex_arg0::Arg0DispatchPaths;
pub use markdown_render::render_markdown_text;
// (tests access modules directly within the crate)

const TUI_LOG_FILE_NAME: &str = "codex-tui.log";
const INTERACTIVE_OTEL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(/*millis*/ 500);

const AUTO_CONNECT_DAEMON_CONNECT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(50);

#[allow(clippy::too_many_arguments)]
async fn start_embedded_app_server(
    arg0_paths: Arg0DispatchPaths,
    config: Config,
    cli_kv_overrides: Vec<(String, toml::Value)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    feedback: codex_feedback::CodexFeedback,
    environment_manager: Arc<EnvironmentManager>,
    embedded_network_policy: codex_app_server_client::EmbeddedNetworkPolicy,
    storage: &mut EmbeddedStorage,
) -> color_eyre::Result<InProcessAppServerClient> {
    // Keep recovery inside each test home even when CODEX_SQLITE_HOME is set.
    // Recovery fixtures can still choose their own paths under that home.
    #[cfg(test)]
    let config = {
        let mut config = config;
        if !config
            .sqlite
            .home()
            .starts_with(config.codex_home.as_path())
        {
            config.sqlite = codex_state::SqliteConfig::new_for_testing(config.codex_home.clone());
        }
        config
    };
    // Keep embedded startup state off the caller's stack during session transitions.
    Box::pin(start_embedded_app_server_with(
        arg0_paths,
        config,
        cli_kv_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        feedback,
        environment_manager,
        embedded_network_policy,
        |args| InProcessAppServerClient::start_with_local_storage(args, storage),
    ))
    .await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AppServerTarget {
    Embedded,
    Cloud,
    LocalDaemon {
        endpoint: RemoteAppServerEndpoint,
        allow_embedded_fallback: bool,
    },
    Remote {
        endpoint: RemoteAppServerEndpoint,
    },
}

impl AppServerTarget {
    fn preserve_selected_backend(&mut self, selection: &resume_picker::SessionSelection) {
        if matches!(
            selection,
            resume_picker::SessionSelection::Resume(_) | resume_picker::SessionSelection::Fork(_)
        ) && let Self::LocalDaemon {
            allow_embedded_fallback,
            ..
        } = self
        {
            *allow_embedded_fallback = false;
        }
    }

    pub(crate) fn uses_remote_workspace(&self) -> bool {
        matches!(self, Self::Remote { .. } | Self::Cloud)
    }

    fn uses_embedded_network_policy(&self) -> bool {
        matches!(
            self,
            Self::Embedded
                | Self::LocalDaemon {
                    allow_embedded_fallback: true,
                    ..
                }
        )
    }

    fn environment_http_client_factory(
        &self,
        config: &Config,
        policy: &codex_app_server_client::EmbeddedNetworkPolicy,
    ) -> codex_http_client::HttpClientFactory {
        let factory = config.http_client_factory();
        match self {
            Self::Embedded
            | Self::LocalDaemon {
                allow_embedded_fallback: true,
                ..
            } => policy.bind(factory),
            Self::LocalDaemon {
                allow_embedded_fallback: false,
                ..
            }
            | Self::Remote { .. }
            | Self::Cloud => factory,
        }
    }

    fn auth_config_for_cloud_loader(&self, mut auth_config: AuthConfig) -> AuthConfig {
        if matches!(self, Self::Remote { .. }) {
            // Remove local auth restrictions before loading credentials for a remote
            // workspace; the remote app server enforces its own authentication policy.
            auth_config.forced_login_method = None;
            auth_config.forced_chatgpt_workspace_id = None;
            auth_config.managed_auth_policy = Default::default();
        }
        auth_config
    }

    async fn connect_session(
        &self,
        prefer_search_mcp: bool,
    ) -> color_eyre::Result<AppServerClient> {
        let mut client = app_server_connection::connect(self).await?;
        if matches!(self, Self::LocalDaemon { .. })
            && prefer_search_mcp
            && let AppServerClient::Remote(daemon) = &mut client
            && update_versions::daemon_supports_search_mcp(
                env!("CARGO_PKG_VERSION"),
                daemon.server_version(),
            )
        {
            daemon.prefer_search_mcp();
        }
        Ok(client)
    }

    fn thread_params_mode(&self) -> ThreadParamsMode {
        match self {
            Self::Embedded | Self::LocalDaemon { .. } => ThreadParamsMode::Embedded,
            Self::Remote { .. } => ThreadParamsMode::Remote,
            Self::Cloud => ThreadParamsMode::Cloud,
        }
    }
}

// TODO(jif) delete after 22/11/2026.
fn remove_legacy_tui_log_file(codex_home: &Path) {
    // Shared append-only TUI logs could grow without bound. Existing processes
    // may still hold the file open, so startup cleanup is best effort.
    let _ = std::fs::remove_file(codex_home.join("log").join(TUI_LOG_FILE_NAME));
}

async fn connect_remote_app_server(
    endpoint: RemoteAppServerEndpoint,
) -> color_eyre::Result<AppServerClient> {
    let app_server = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        required_human_approval: true,
        endpoint,
        client_name: "codex-tui".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    })
    .await
    .wrap_err("failed to connect to remote app server")?;
    Ok(AppServerClient::Remote(app_server))
}

async fn maybe_probe_default_daemon_socket(codex_home: &Path) -> Option<AbsolutePathBuf> {
    let socket_path = codex_app_server_client::app_server_control_socket_path(codex_home).ok()?;
    #[cfg(windows)]
    let (validated_path, _directory) =
        codex_uds::validate_private_socket_path(socket_path.as_path()).ok()?;
    #[cfg(windows)]
    let validated_path = AbsolutePathBuf::from_absolute_path_checked(validated_path).ok()?;
    #[cfg(windows)]
    let probe_path = validated_path.as_path();
    #[cfg(not(windows))]
    let probe_path = socket_path.as_path();
    match tokio::time::timeout(
        AUTO_CONNECT_DAEMON_CONNECT_TIMEOUT,
        codex_uds::UnixStream::connect(probe_path),
    )
    .await
    {
        Ok(Ok(_stream)) => {
            #[cfg(windows)]
            _stream.ensure_non_elevated_peer().ok()?;
            Some(socket_path)
        }
        Ok(Err(err)) => {
            tracing::debug!(%err, socket_path = %socket_path.display(), "skipping default app-server daemon socket");
            None
        }
        Err(_) => {
            tracing::debug!(
                socket_path = %socket_path.display(),
                timeout_ms = AUTO_CONNECT_DAEMON_CONNECT_TIMEOUT.as_millis(),
                "timed out probing default app-server daemon socket"
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_app_server(
    target: &mut AppServerTarget,
    settings: &LocalSettings,
    arg0_paths: Arg0DispatchPaths,
    config: Config,
    cli_kv_overrides: Vec<(String, toml::Value)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    feedback: codex_feedback::CodexFeedback,
    environment_manager: Arc<EnvironmentManager>,
    embedded_network_policy: codex_app_server_client::EmbeddedNetworkPolicy,
    storage: &mut EmbeddedStorage,
) -> color_eyre::Result<AppServerClient> {
    if *target == AppServerTarget::Cloud {
        return cloud_backend::connect_cli(
            &config,
            loader_overrides,
            strict_config,
            codex_cloud_config::managed_config_bundle_loader_for_auth,
        )
        .await;
    }
    if let Some(client) = connect_or_fallback(target, settings.prefer_search_mcp).await? {
        return Ok(client);
    }
    start_embedded_app_server(
        arg0_paths,
        config,
        cli_kv_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        feedback,
        environment_manager,
        embedded_network_policy,
        storage,
    )
    .await
    .map(AppServerClient::InProcess)
}

async fn connect_or_fallback(
    target: &mut AppServerTarget,
    prefer_search_mcp: bool,
) -> color_eyre::Result<Option<AppServerClient>> {
    if *target == AppServerTarget::Embedded {
        return Ok(None);
    }
    match target.connect_session(prefer_search_mcp).await {
        Ok(client) => Ok(Some(client)),
        Err(err) => match target {
            AppServerTarget::LocalDaemon {
                allow_embedded_fallback: true,
                ..
            } => {
                tracing::debug!(%err, "local daemon connection failed; falling back to embedded");
                *target = AppServerTarget::Embedded;
                Ok(None)
            }
            AppServerTarget::LocalDaemon { .. } => Err(color_eyre::eyre::eyre!(
                "{err:#}\n{}",
                daemon_startup::FAILURE_HINT
            )),
            _ => Err(err),
        },
    }
}

#[cfg(test)]
pub(crate) async fn start_app_server_for_picker(
    backend_id: crate::backend_id::BackendId,
    config: &Config,
    target: &AppServerTarget,
    cli_kv_overrides: Vec<(String, toml::Value)>,
    loader_overrides: LoaderOverrides,
    environment_manager: Arc<EnvironmentManager>,
) -> color_eyre::Result<AppServerSession> {
    let mut target = target.clone();
    // The picker must connect to the backend that owns the supplied ID.
    if let AppServerTarget::LocalDaemon {
        allow_embedded_fallback,
        ..
    } = &mut target
    {
        *allow_embedded_fallback = false;
    }
    let embedded_network_policy =
        codex_app_server_client::EmbeddedNetworkPolicy::load(&loader_overrides).await;
    let app_server = start_app_server(
        &mut target,
        &LocalSettings::from_layers(&config.codex_home, &config.config_layer_stack)?,
        Arg0DispatchPaths::default(),
        config.clone(),
        cli_kv_overrides,
        loader_overrides,
        /*strict_config*/ false,
        CloudConfigBundleLoader::default(),
        codex_feedback::CodexFeedback::new(),
        environment_manager,
        embedded_network_policy,
        &mut EmbeddedStorage::default(),
    )
    .await?;
    Ok(
        AppServerSession::new(backend_id, app_server, target.thread_params_mode())
            .with_local_codex_home(&config.codex_home),
    )
}

#[cfg(test)]
pub(crate) async fn start_embedded_app_server_for_picker(
    config: &Config,
) -> color_eyre::Result<AppServerSession> {
    start_embedded_app_server_for_test(config, Arg0DispatchPaths::default()).await
}

#[cfg(test)]
async fn start_embedded_app_server_for_test(
    config: &Config,
    arg0_paths: Arg0DispatchPaths,
) -> color_eyre::Result<AppServerSession> {
    // Keep the shared test fixture's frame independent of embedded startup size.
    let app_server = Box::pin(start_embedded_app_server(
        arg0_paths,
        config.clone(),
        Vec::new(),
        LoaderOverrides::without_managed_config_for_tests(),
        /*strict_config*/ false,
        CloudConfigBundleLoader::default(),
        codex_feedback::CodexFeedback::new(),
        Arc::new(EnvironmentManager::default_for_tests()),
        Default::default(),
        &mut EmbeddedStorage::default(),
    ))
    .await?;
    Ok(AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::InProcess(app_server),
        ThreadParamsMode::Embedded,
    )
    .with_local_codex_home(&config.codex_home))
}

#[allow(clippy::too_many_arguments)]
async fn start_embedded_app_server_with<F, Fut>(
    arg0_paths: Arg0DispatchPaths,
    config: Config,
    cli_kv_overrides: Vec<(String, toml::Value)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    feedback: codex_feedback::CodexFeedback,
    environment_manager: Arc<EnvironmentManager>,
    embedded_network_policy: codex_app_server_client::EmbeddedNetworkPolicy,
    start_client: F,
) -> color_eyre::Result<InProcessAppServerClient>
where
    F: FnOnce(InProcessClientStartArgs) -> Fut,
    Fut: Future<Output = std::io::Result<InProcessAppServerClient>>,
{
    let config_warnings = config
        .startup_warnings
        .iter()
        .map(|warning| ConfigWarningNotification {
            summary: warning.clone(),
            details: None,
            path: None,
            range: None,
        })
        .collect();
    let client = start_client(InProcessClientStartArgs {
        required_human_approval: true,
        arg0_paths,
        config: Arc::new(config),
        cli_overrides: cli_kv_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        embedded_network_policy,
        feedback,
        log_db: None,
        state_db: None,
        environment_manager,
        config_warnings,
        session_source: serde_json::from_value(serde_json::json!("cli"))
            .unwrap_or_else(|err| panic!("cli session source should deserialize: {err}")),
        enable_codex_api_key_env: false,
        client_name: "codex-tui".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    })
    .await
    .wrap_err("failed to start embedded app server")?;
    Ok(client)
}

async fn shutdown_app_server_if_present(app_server: Option<AppServerSession>) {
    if let Some(app_server) = app_server
        && let Err(err) = app_server.shutdown().await
    {
        warn!(%err, "Failed to shut down temporary embedded app server");
    }
}

/// Shut down the startup app server before restoring its terminal and ending its session.
async fn shutdown_startup_session(
    app_server: Option<AppServerSession>,
    terminal_restore_guard: &mut TerminalRestoreGuard,
) {
    shutdown_app_server_if_present(app_server).await;
    terminal_restore_guard.restore_silently();
}

fn session_target_from_app_server_thread(
    backend_id: crate::backend_id::BackendId,
    thread: AppServerThread,
) -> Option<resume_picker::SessionTarget> {
    match ThreadId::from_string(&thread.id) {
        Ok(thread_id) => Some(resume_picker::SessionTarget {
            backend_id,
            path: thread.path,
            thread_id,
            cwd: Some(thread.cwd.to_path_buf()),
            history_mode: Some(thread.history_mode),
        }),
        Err(err) => {
            warn!(
                thread_id = thread.id,
                %err,
                "Ignoring app-server thread with invalid thread id during TUI session lookup"
            );
            None
        }
    }
}

pub(crate) fn resume_source_kinds(include_non_interactive: bool) -> Vec<ThreadSourceKind> {
    let mut source_kinds = vec![ThreadSourceKind::Cli, ThreadSourceKind::VsCode];
    if include_non_interactive {
        // `thread/list` treats omitted and empty `sourceKinds` as interactive-only,
        // so include-non-interactive has to name the user-resumable non-interactive
        // sources explicitly until the API grows an unfiltered request.
        source_kinds.extend([ThreadSourceKind::Exec, ThreadSourceKind::AppServer]);
    }
    source_kinds
}

async fn lookup_startup_session_target(
    action: resume_picker::SessionPickerAction,
    app_server: &mut AppServerSession,
    config: &Config,
    id_or_name: &str,
) -> color_eyre::Result<Option<resume_picker::SessionTarget>> {
    // Cloud startup has no attachment for thread/read. Resume or fork by
    // UUID, resolving names through the Cloud inventory first.
    if app_server.thread_params_mode() == ThreadParamsMode::Cloud {
        if let Ok(thread_id) = ThreadId::from_string(id_or_name) {
            return Ok(Some(resume_picker::SessionTarget {
                backend_id: app_server.backend_id(),
                thread_id,
                path: None,
                cwd: None,
                history_mode: None,
            }));
        }
        return Ok(named_session_lookup::lookup(
            app_server,
            config.codex_home.as_path(),
            id_or_name,
            &[named_session_lookup::SessionCollection::Active],
            &[resume_source_kinds(/*include_non_interactive*/ false)],
            Some(Vec::new()),
            named_session_lookup::LabelVerification::CloudStartupInventory,
        )
        .await?
        .and_then(|thread| {
            session_target_from_app_server_thread(app_server.backend_id(), thread)
        }));
    }
    lookup_session_target_with_app_server(action, app_server, config, id_or_name).await
}

async fn lookup_session_target_with_app_server(
    action: resume_picker::SessionPickerAction,
    app_server: &mut AppServerSession,
    config: &Config,
    id_or_name: &str,
) -> color_eyre::Result<Option<resume_picker::SessionTarget>> {
    if let Ok(thread_id) = ThreadId::from_string(id_or_name) {
        let thread = match app_server
            .thread_read(thread_id, /*include_turns*/ false)
            .await
        {
            Ok(thread) => thread,
            Err(err) => {
                // Startup displays only the outer error. Expose the RPC failure without raw data.
                let mut err = err.downcast::<TypedRequestError>()?;
                if let TypedRequestError::Server { source, .. } = &mut err {
                    if source.code == app_server_session::JSONRPC_INVALID_REQUEST
                        && source.message == format!("thread not loaded: {thread_id}")
                    {
                        return Ok(None);
                    }
                    source.data = None;
                }
                return Err(err.into());
            }
        };
        let target = session_target_from_app_server_thread(app_server.backend_id(), thread)
            .filter(|target| target.thread_id == thread_id)
            .ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "thread/read returned an unexpected session ID for {thread_id}"
                )
            })?;
        return Ok(Some(target));
    }

    let model_providers = match action {
        resume_picker::SessionPickerAction::Resume => Some(Vec::new()),
        resume_picker::SessionPickerAction::Fork => app_server
            .history_model_provider(config)
            .await?
            .map(|provider| vec![provider]),
    };
    Ok(named_session_lookup::lookup(
        app_server,
        config.codex_home.as_path(),
        id_or_name,
        &[named_session_lookup::SessionCollection::Active],
        &[resume_source_kinds(/*include_non_interactive*/ false)],
        model_providers,
        named_session_lookup::LabelVerification::ReadThread,
    )
    .await?
    .and_then(|thread| session_target_from_app_server_thread(app_server.backend_id(), thread)))
}

async fn lookup_latest_session_target_with_app_server(
    action: resume_picker::SessionPickerAction,
    app_server: &mut AppServerSession,
    config: &Config,
    cwd_filter: Option<&Path>,
    include_non_interactive: bool,
) -> color_eyre::Result<Option<resume_picker::SessionTarget>> {
    let model_providers = match action {
        resume_picker::SessionPickerAction::Resume => Some(Vec::new()),
        resume_picker::SessionPickerAction::Fork => app_server
            .history_model_provider(config)
            .await?
            .map(|provider| vec![provider]),
    };
    let uses_remote_workspace = app_server.uses_remote_workspace();
    for lookup_mode in [
        LatestSessionLookupMode::StateDbOnly,
        LatestSessionLookupMode::ScanAndRepair,
    ] {
        let response = app_server
            .discover_threads(latest_session_lookup_params(
                model_providers.clone(),
                cwd_filter,
                include_non_interactive,
                lookup_mode,
            ))
            .await;
        let response = match response {
            Err(_) if lookup_mode == LatestSessionLookupMode::StateDbOnly => continue,
            response => response?,
        };
        let target = response.data.into_iter().find_map(|thread| {
            session_target_from_app_server_thread(app_server.backend_id(), thread)
        });
        if let Some(target) = target
            && (uses_remote_workspace
                || match target.path.as_deref() {
                    Some(path) => codex_rollout::existing_rollout_path(path).await.is_some(),
                    None => false,
                })
        {
            return Ok(Some(target));
        }
    }
    Ok(None)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LatestSessionLookupMode {
    StateDbOnly,
    ScanAndRepair,
}

fn latest_session_lookup_params(
    model_providers: Option<Vec<String>>,
    cwd_filter: Option<&Path>,
    include_non_interactive: bool,
    lookup_mode: LatestSessionLookupMode,
) -> ThreadListParams {
    ThreadListParams {
        include_attached_threads: false,
        current_account_only: true,
        included_thread_ids: None,
        excluded_thread_ids: None,
        attached_to_thread_id: None,
        originators: None,
        cursor: None,
        limit: Some(1),
        sort_key: Some(AppServerThreadSortKey::UpdatedAt),
        sort_direction: None,
        model_providers,
        source_kinds: Some(resume_source_kinds(include_non_interactive)),
        archived: Some(false),
        section_id: None,
        project_id: None,
        parent_thread_id: None,
        ancestor_thread_id: None,
        cwd: cwd_filter.map(|cwd| ThreadListCwdFilter::One(cwd.to_string_lossy().into_owned())),
        use_state_db_only: match lookup_mode {
            LatestSessionLookupMode::StateDbOnly => true,
            LatestSessionLookupMode::ScanAndRepair => false,
        },
        search_term: None,
    }
}

fn config_cwd_for_app_server_target(
    cwd: Option<&Path>,
    app_server_target: &AppServerTarget,
    default_environment_is_remote: bool,
) -> std::io::Result<Option<AbsolutePathBuf>> {
    if matches!(app_server_target, AppServerTarget::Remote { .. })
        || (default_environment_is_remote && *app_server_target != AppServerTarget::Cloud)
    {
        return Ok(None);
    }

    let cwd = match cwd {
        Some(path) => {
            AbsolutePathBuf::from_absolute_path(canonicalize_existing_preserving_symlinks(path)?)
        }
        None => AbsolutePathBuf::current_dir(),
    }?;
    Ok(Some(cwd))
}

fn uses_remote_workspace_or_environment(
    app_server_target: &AppServerTarget,
    environment_manager: &EnvironmentManager,
) -> bool {
    app_server_target.uses_remote_workspace()
        || environment_manager
            .default_environment()
            .is_some_and(|environment| environment.is_remote())
}

fn backend_preference_local_cwd(
    config_cwd: &Path,
    app_server_target: &AppServerTarget,
    environment_manager: &EnvironmentManager,
) -> Option<PathBuf> {
    if *app_server_target != AppServerTarget::Cloud
        && uses_remote_workspace_or_environment(app_server_target, environment_manager)
    {
        std::env::current_dir().ok()
    } else {
        Some(config_cwd.to_path_buf())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "validate selection even after the picker connection is closed"
)]
async fn resolve_startup_resume_or_fork_cwd(
    backend_id: crate::backend_id::BackendId,
    tui: &mut Tui,
    current_cwd: &Path,
    local_settings: &LocalSettings,
    app_server: Option<&mut AppServerSession>,
    session_selection: &resume_picker::SessionSelection,
    cwd_override: Option<&Path>,
    uses_remote_workspace: bool,
    requires_remote_cwd_override: bool,
) -> color_eyre::Result<ResolveCwdOutcome> {
    let Some((action, target_session)) = (match session_selection {
        resume_picker::SessionSelection::Resume(target_session) => {
            Some((CwdPromptAction::Resume, target_session))
        }
        resume_picker::SessionSelection::Fork(target_session) => {
            Some((CwdPromptAction::Fork, target_session))
        }
        _ => None,
    }) else {
        return Ok(ResolveCwdOutcome::Continue(None));
    };
    target_session.ensure_backend(backend_id)?;
    let resume_cwd_mode = effective_resume_cwd_mode(local_settings.tui.resume_cwd, cwd_override);
    if requires_remote_cwd_override
        && cwd_override.is_none()
        && matches!(resume_cwd_mode, Some(ResumeCwdMode::Current))
    {
        color_eyre::eyre::bail!(
            "`tui.resume_cwd = \"current\"` requires `--cd` when using a remote workspace"
        );
    }
    if uses_remote_workspace {
        return Ok(ResolveCwdOutcome::Continue(Some(current_cwd.to_path_buf())));
    }

    let history_cwd = if matches!(resume_cwd_mode, Some(ResumeCwdMode::Current)) {
        None
    } else if let Some(cwd) = &target_session.cwd {
        Some(cwd.clone())
    } else if let Some(app_server) = app_server {
        read_session_cwd(app_server, target_session.thread_id).await
    } else {
        None
    };
    resolve_cwd_for_resume_or_fork(
        tui,
        local_settings,
        history_cwd,
        action,
        ResumeCwdContext {
            current_cwd,
            remembered_current_cwd: current_cwd,
            allow_remember_current: !requires_remote_cwd_override || cwd_override.is_some(),
            mode: resume_cwd_mode,
        },
    )
    .await
}

fn should_load_configured_environments(
    loader_overrides: &LoaderOverrides,
    app_server_target: &AppServerTarget,
) -> bool {
    !loader_overrides.ignore_user_config && !app_server_target.uses_remote_workspace()
}

fn latest_session_cwd_filter<'a>(
    uses_remote_workspace: bool,
    remote_cwd_override: Option<&'a Path>,
    config: &'a Config,
    show_all: bool,
) -> Option<&'a Path> {
    if show_all {
        return None;
    }

    if uses_remote_workspace {
        remote_cwd_override
    } else {
        Some(config.cwd.as_path())
    }
}

fn app_server_target_for_launch(
    cloud: bool,
    explicit_remote_endpoint: Option<RemoteAppServerEndpoint>,
    default_daemon_socket: Option<AbsolutePathBuf>,
    can_reuse_implicit_local_daemon: bool,
    workload_identity_selected: bool,
    exec_server_url: Option<&std::ffi::OsStr>,
) -> std::io::Result<AppServerTarget> {
    if cloud {
        if explicit_remote_endpoint.is_some() || workload_identity_selected {
            return Err(std::io::Error::other(
                "--cloud cannot use a remote app-server endpoint or workload identity",
            ));
        }
        return Ok(AppServerTarget::Cloud);
    }
    if workload_identity_selected {
        if explicit_remote_endpoint.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "workload identity must be configured on the remote app-server host",
            ));
        }
        return Ok(AppServerTarget::Embedded);
    }
    Ok(match explicit_remote_endpoint {
        Some(RemoteAppServerEndpoint::UnixSocket { socket_path })
            if default_daemon_socket.as_ref() == Some(&socket_path) =>
        {
            AppServerTarget::LocalDaemon {
                endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
                allow_embedded_fallback: false,
            }
        }
        Some(endpoint) => AppServerTarget::Remote { endpoint },
        // A shared daemon cannot adopt this invocation's executor selection.
        None if can_reuse_implicit_local_daemon && exec_server_url.is_none() => {
            default_daemon_socket.map_or(AppServerTarget::Embedded, |socket_path| {
                AppServerTarget::LocalDaemon {
                    allow_embedded_fallback: true,
                    endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
                }
            })
        }
        None => AppServerTarget::Embedded,
    })
}

async fn cloud_config_bundle_for_app_server_target(
    app_server_target: &AppServerTarget,
    bootstrap_config: &ConfigTomlLoadResult,
    codex_home: &Path,
    embedded_network_policy: &codex_app_server_client::EmbeddedNetworkPolicy,
    resolution: Option<&codex_config::ConfigServerResolution>,
) -> std::io::Result<CloudConfigBundleLoader> {
    managed_config_bundle_loader_for_storage(
        embedded_network_policy
            .bind_bootstrap_auth(app_server_target.auth_config_for_cloud_loader(
                bootstrap_auth_config(codex_home, bootstrap_config)?,
            )),
        bootstrap_config.config_layer_stack.requirements_toml(),
        /*enable_codex_api_key_env*/ false,
        resolution,
    )
    .await
}

fn loader_overrides_are_default(loader_overrides: &LoaderOverrides) -> bool {
    let loader_overrides_are_default = loader_overrides.user_config_path.is_none()
        && loader_overrides.user_config_profile.is_none()
        && loader_overrides.managed_config_path.is_none()
        && loader_overrides.system_config_path.is_none()
        && loader_overrides.system_requirements_path.is_none()
        && !loader_overrides.ignore_managed_requirements
        && !loader_overrides.ignore_user_config
        && !loader_overrides.ignore_user_and_project_exec_policy_rules
        && loader_overrides
            .macos_managed_config_requirements_base64
            .is_none();
    #[cfg(target_os = "macos")]
    let loader_overrides_are_default =
        loader_overrides_are_default && loader_overrides.managed_preferences_base64.is_none();
    loader_overrides_are_default
}

/// Restore terminal modes before a fatal startup exit bypasses destructor cleanup.
fn restore_terminal_before_fatal_exit() {
    if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        let _ = tui::restore_after_exit();
    }
    startup_recovery::print_migration_hint();
    startup_recovery::print_unsent_draft();
}

/// Construct a large future outside its caller's poll frame before boxing it.
/// `Box::pin(large_future())` can still reserve the future's full size on that stack.
#[inline(never)]
fn box_future<F: std::future::Future>(create: impl FnOnce() -> F) -> std::pin::Pin<Box<F>> {
    Box::pin(create())
}

// Keep boxed call sites shaped like ordinary calls, without closure indentation.
macro_rules! boxed_future {
    ($future:expr) => {
        $crate::box_future(|| $future)
    };
}
pub(crate) use boxed_future;

pub async fn run_main(
    cli: Cli,
    arg0_paths: Arg0DispatchPaths,
    loader_overrides: LoaderOverrides,
    explicit_remote_endpoint: Option<RemoteAppServerEndpoint>,
) -> std::io::Result<AppExitInfo> {
    // Even a recovered daemon handshake error can install eyre's default handler.
    color_eyre::install().map_err(std::io::Error::other)?;
    #[cfg(not(target_os = "linux"))]
    system_motion::initialize().await;
    startup_recovery::scope(async move {
        // The Linux portal can stall. Overlap its bounded lookup with validation and
        // bootstrap loading, but join it before deriving any animation settings.
        #[cfg(target_os = "linux")]
        let mut motion = tokio::task::JoinSet::new();
        #[cfg(target_os = "linux")]
        motion.spawn(system_motion::initialize());
        let motion_ready = async {
            #[cfg(target_os = "linux")]
            motion
                .join_next()
                .await
                .transpose()
                .map_err(std::io::Error::other)?;
            Ok(system_motion::mode())
        };
        // Startup retains a large future for the whole session. Keep it off callers' stacks,
        // which also need room to construct a replacement chat widget on `/new`.
        let result = boxed_future!(startup_orchestration::run_main_inner(
            cli,
            arg0_paths,
            loader_overrides,
            explicit_remote_endpoint,
            motion_ready,
        ))
        .await;
        // An early return must cancel and drain the lookup without waiting for the portal.
        #[cfg(target_os = "linux")]
        motion.shutdown().await;
        let result = match result {
            Err(err) if startup_draft::StartupCancelled::matches(&err) => {
                Ok(AppExitInfo::default())
            }
            Err(err) => {
                restore_terminal_before_fatal_exit();
                Err(err)
            }
            Ok(info) if matches!(&info.exit_reason, ExitReason::Fatal(_)) => {
                restore_terminal_before_fatal_exit();
                Ok(info)
            }
            result => result,
        };
        // A canceled picker or a switch to Agents can skip chat entirely.
        startup_recovery::print_migration_hint();
        result
    })
    .await
}

fn draw_loading_sessions(tui: &mut Tui) -> std::io::Result<()> {
    tui.draw(/*height*/ 1, |frame| {
        frame.render_widget_ref(&resume_picker::loading_sessions_line(), frame.area());
    })
}

fn clear_inline_loading(tui: &mut Tui, cli: &Cli) {
    if cli.resume_picker && !tui.is_alt_screen_active() {
        // Draw so the viewport follows the shell cursor after suspend/resume.
        let _ = tui.draw(/*height*/ 0, |_| {});
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ratatui_app(
    mut cli: Cli,
    arg0_paths: Arg0DispatchPaths,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    mut app_server_target: AppServerTarget,
    connection: Option<(AppServerClient, app_server_session::NetworkPolicy)>,
    remote_cwd_override: Option<PathBuf>,
    initial_config: Config,
    mut local_settings: LocalSettings,
    statusline_metrics: statusline_metrics::StatuslineMetrics,
    analytics_enabled: Option<bool>,
    manually_selected_oss_provider: Option<String>,
    overrides: ConfigOverrides,
    cli_kv_overrides: Vec<(String, toml::Value)>,
    mut cloud_config_bundle: CloudConfigBundleLoader,
    policy_base_url: Option<String>,
    feedback: codex_feedback::CodexFeedback,
    environment_manager: Arc<EnvironmentManager>,
    embedded_network_policy: codex_app_server_client::EmbeddedNetworkPolicy,
    mut embedded_storage: EmbeddedStorage,
    cloud_preview_available: bool,
    managed_worktree: Option<ManagedTuiWorktree>,
    daemon_startup_warning: Option<String>,
    managed_daemon: bool,
    launch_telemetry: daemon_telemetry::Launch<
        impl FnOnce(&'static str) -> terminal_size_telemetry::LaunchTags,
    >,
    startup_draft: startup_draft::StartupDraft,
) -> color_eyre::Result<AppExitInfo> {
    let tui_log_dir = local_settings.log_root();
    // Capture host credentials and project inputs before resume/fork reloads executor config.
    let mut backend_preference_context = app::backend_selection::BackendPreferenceContext::new(
        &initial_config,
        backend_preference_local_cwd(
            initial_config.cwd.as_path(),
            &app_server_target,
            &environment_manager,
        ),
    );
    backend_preference_context.cli_cloud_environment = cli.cloud.environment.clone();
    let backend_id = crate::backend_id::BackendId::new();
    let uses_remote_workspace = app_server_target.uses_remote_workspace();
    let launch_policy = environment_manager
        .http_client_factory()
        .network_policy()
        .clone();
    let workload_identity_selected = is_workload_identity_selected();

    tooltips::announcement::prewarm(initial_config.http_client_factory());

    // Forward panic reports through tracing so they appear in the UI status
    // line, but do not swallow the default/color-eyre panic handler.
    // Chain to the previous hook so users still get a rich panic report
    // (including backtraces) after we restore the terminal.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = tui::restore_after_exit();
        tracing::error!("panic: {info}");
        prev_hook(info);
    }));
    let (mut tui, mut terminal_restore_guard, mut startup_draft) = startup_draft.into_parts();

    #[cfg(not(debug_assertions))]
    {
        use crate::update_prompt::UpdatePromptOutcome;

        let skip_update_prompt = cli.prompt.as_ref().is_some_and(|prompt| !prompt.is_empty());
        if !skip_update_prompt {
            startup_draft.flush_pending_events(&mut tui).await?;
            match update_prompt::run_update_prompt_if_needed(
                &mut tui,
                &local_settings,
                &launch_policy,
            )
            .await?
            {
                UpdatePromptOutcome::Continue => {}
                UpdatePromptOutcome::RunUpdate(action) => {
                    terminal_restore_guard.restore()?;
                    launch_telemetry.record("update_requested");
                    return Ok(AppExitInfo {
                        update_action: Some(action),
                        ..Default::default()
                    });
                }
            }
        }
    }

    // A picker can reload configuration in the selected thread's cwd. Keep
    // the launch server's storage location even when relative paths resolve
    // differently there. The server still opens and owns the databases.
    // Login can refresh managed requirements. They take precedence over
    // the picker location, including changes to the journal policy.
    let requirements = initial_config.config_layer_stack.requirements_toml();
    let launch_home = requirements.sqlite_home.clone();
    let launch_logs = requirements.log_dir.clone();
    let log_user_prompt = initial_config.otel.log_user_prompt;
    let launch_cwd = initial_config.cwd.clone();
    let launch_storage = initial_config.sqlite_config().clone();
    let (mut connected_client, network_policy) = connection.unzip();
    let mut connect = async |target: &mut AppServerTarget,
                             config: &Config,
                             settings: &LocalSettings,
                             bundle: &CloudConfigBundleLoader| {
        if let Some(client) = connected_client.take() {
            return Ok(client);
        }
        let mut config = config.clone();
        let requirements = config.config_layer_stack.requirements_toml();
        if config.cwd != launch_cwd && requirements.sqlite_home == launch_home {
            config.sqlite = if requirements.log_dir == launch_logs {
                launch_storage.clone().enable_delete_mode_on_nfs(
                    requirements
                        .unsafe_enforce_sqlite_journal_mode
                        .unwrap_or_default(),
                )
            } else {
                config.sqlite.with_state_home_from(&launch_storage)?
            };
        }
        Box::pin(start_app_server(
            target,
            settings,
            arg0_paths.clone(),
            config,
            cli_kv_overrides.clone(),
            loader_overrides.clone(),
            strict_config,
            bundle.clone(),
            feedback.clone(),
            environment_manager.clone(),
            embedded_network_policy.clone(),
            &mut embedded_storage,
        ))
        .await
    };
    if cli.resume_picker && network_policy.is_none() {
        draw_loading_sessions(&mut tui)?;
    }
    let startup_app_server = startup_draft
        .run_until(
            &mut tui,
            connect(
                &mut app_server_target,
                &initial_config,
                &local_settings,
                &cloud_config_bundle,
            ),
        )
        .await;
    let mut app_server_session = match startup_app_server {
        Ok(Ok(app_server)) => {
            tui.terminal_size_tags = launch_telemetry.record(match &app_server_target {
                AppServerTarget::Embedded => "in_process",
                AppServerTarget::LocalDaemon { .. } => "local_daemon",
                AppServerTarget::Remote { .. } => "remote",
                AppServerTarget::Cloud => "cloud",
            });
            AppServerSession::new(
                backend_id,
                app_server,
                app_server_target.thread_params_mode(),
            )
            .with_local_codex_home(&initial_config.codex_home)
        }
        Ok(Err(err)) => {
            clear_inline_loading(&mut tui, &cli);
            terminal_restore_guard.restore_silently();
            return Err(err);
        }
        Err(err) => {
            clear_inline_loading(&mut tui, &cli);
            terminal_restore_guard.restore_silently();
            return Err(err.into());
        }
    }
    .with_remote_cwd_override(remote_cwd_override.clone());
    app_server_session.network_policy = network_policy;
    // A model pull can be expensive. Wait for embedded storage to open, including
    // when a daemon connection just fell back to the embedded server.
    if app_server_target.uses_embedded_network_policy()
        && let Some(provider_id) = overrides.model_provider.as_deref()
    {
        let setup = async {
            startup_draft.flush_pending_events(&mut tui).await?;
            startup_orchestration::prepare_oss_provider(&mut tui, &initial_config, provider_id)
                .await
        };
        if let Err(err) = setup.await {
            shutdown_startup_session(Some(app_server_session), &mut terminal_restore_guard).await;
            return Err(err.into());
        }
    }
    if let Some(provider) = manually_selected_oss_provider.as_deref() {
        match startup_draft
            .run_until(
                &mut tui,
                config_update::write_config_batch(
                    app_server_session.request_handle(),
                    vec![config_update::build_oss_provider_edit(provider)],
                ),
            )
            .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    %err,
                    provider,
                    "Failed to persist selected OSS provider preference"
                );
            }
            Err(err) => {
                clear_inline_loading(&mut tui, &cli);
                shutdown_startup_session(Some(app_server_session), &mut terminal_restore_guard)
                    .await;
                return Err(err.into());
            }
        }
    }
    app_server_session.model_provider_override = overrides.model_provider.clone();
    let mut app_server = Some(app_server_session);
    // Folder consent runs after the picker resolves the actual destination.
    let should_show_trust_screen_flag = false;
    #[cfg(target_os = "windows")]
    let mut trust_decision_was_made = false;
    let mut startup_model_provider = initial_config.model_provider_id.clone();
    let Some(active_app_server) = app_server.as_mut() else {
        unreachable!("app server should exist when auth is required");
    };
    let login_status = startup_draft
        .run_until(
            &mut tui,
            get_login_status(active_app_server, &initial_config),
        )
        .await;
    clear_inline_loading(&mut tui, &cli);
    let (login_status, mut startup_account) = match login_status {
        Ok(Ok((login_status, account))) => (login_status, Some(account)),
        Ok(Err(err)) => {
            shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
            return Err(err);
        }
        Err(err) => {
            shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
            return Err(err.into());
        }
    };
    let requires_openai_auth = startup_account
        .as_ref()
        .is_some_and(|account| account.requires_openai_auth);
    let should_show_onboarding = should_show_onboarding(
        login_status,
        requires_openai_auth,
        should_show_trust_screen_flag,
    );

    let mut config = if should_show_onboarding {
        if let Err(err) = startup_draft.flush_pending_events(&mut tui).await {
            shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
            return Err(err.into());
        }
        // Authentication can change while any interactive onboarding screen is open.
        startup_account = None;
        let show_login_screen = should_show_login_screen(login_status, requires_openai_auth);
        let show_wizard = |feature| {
            should_show_provider_setup_wizard(
                login_status,
                requires_openai_auth,
                &initial_config,
                &app_server_target,
                feature,
            )
        };
        let onboarding_result = run_onboarding_app(
            OnboardingScreenArgs {
                show_login_screen,
                bedrock_setup_enabled: show_wizard(Feature::BedrockSetupWizard),
                gcp_setup_enabled: show_wizard(Feature::GcpSetupWizard),
                gateway_setup_enabled: show_wizard(Feature::GatewaySetupWizard)
                    && app_server.as_ref().is_some_and(|server| {
                        server
                            .client_provider_override_for_new_chats(&initial_config)
                            .is_none()
                    }),
                show_trust_screen: should_show_trust_screen_flag,
                remote_project_trust: None,
                login_status,
                app_server_target: app_server_target.clone(),
                app_server_request_handle: app_server
                    .as_ref()
                    .map(AppServerSession::request_handle),
                config: initial_config.clone(),
                local_settings: local_settings.clone(),
            },
            if show_login_screen {
                app_server.as_mut()
            } else {
                None
            },
            &mut tui,
        )
        .await;
        let onboarding_result = match onboarding_result {
            Ok(onboarding_result) => onboarding_result,
            Err(err) => {
                shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                return Err(err);
            }
        };
        if onboarding_result.should_exit {
            shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
            let _ = tui.terminal.clear();
            return Ok(AppExitInfo::default());
        }
        #[cfg(target_os = "windows")]
        {
            trust_decision_was_made =
                !uses_remote_workspace && onboarding_result.directory_trust_persisted;
        }
        if let Some(selected_id) = onboarding_result.selected_gateway {
            // Account state belongs to the provider captured by the embedded server at startup.
            let mut selected = startup_draft
                .run_until(
                    &mut tui,
                    load_config_or_exit_with_fallback_cwd(
                        cli_kv_overrides.clone(),
                        overrides.clone(),
                        loader_overrides.clone(),
                        cloud_config_bundle.clone(),
                        strict_config,
                        /*fallback_cwd*/ None,
                        managed_worktree.as_ref(),
                    ),
                )
                .await?;
            color_eyre::eyre::ensure!(
                selected.model_provider_id == selected_id,
                "The current configuration selects {} instead of {selected_id}.",
                selected.model_provider_id
            );
            embedded_network_policy.bind_config(&mut selected);
            shutdown_app_server_if_present(app_server.take()).await;
            let client = startup_draft
                .run_until(
                    &mut tui,
                    connect(
                        &mut app_server_target,
                        &selected,
                        &local_settings,
                        &cloud_config_bundle,
                    ),
                )
                .await??;
            let mut server =
                AppServerSession::new(backend_id, client, app_server_target.thread_params_mode())
                    .with_local_codex_home(&selected.codex_home)
                    .with_remote_cwd_override(remote_cwd_override.clone());
            if let Err(err) = boxed_future!(onboarding::authenticate_gateway(
                &mut tui,
                &mut server,
                &selected
            ))
            .await
            {
                shutdown_startup_session(Some(server), &mut terminal_restore_guard).await;
                return Err(err);
            }
            startup_model_provider = selected_id;
            app_server = Some(server);
        }
        let reloaded_config = startup_draft
            .run_until(&mut tui, async {
                // If this onboarding run included the login step, always refresh the cloud config
                // bundle and rebuild config. This avoids missing newly available cloud-managed
                // policy due to login status detection edge cases.
                if show_login_screen && !uses_remote_workspace && !workload_identity_selected {
                    cloud_config_bundle = managed_config_bundle_loader_for_storage(
                        embedded_network_policy.bind_bootstrap_auth(AuthConfig {
                            chatgpt_base_url: policy_base_url,
                            ..initial_config.auth_config()
                        }),
                        initial_config.config_layer_stack.requirements_toml(),
                        /*enable_codex_api_key_env*/ false,
                        // The server may have started requiring OAuth during onboarding.
                        cloud_config_bundle
                            .config_server_resolution()
                            .filter(|resolution| resolution.resolved.oauth.is_some()),
                    )
                    .await?;
                }

                // Reload config when persisted trust or auth changes alter the current process.
                Ok::<_, std::io::Error>(
                    if !uses_remote_workspace
                        && (onboarding_result.directory_trust_persisted || show_login_screen)
                    {
                        let config = load_config_or_exit_with_fallback_cwd(
                            cli_kv_overrides.clone(),
                            overrides.clone(),
                            loader_overrides.clone(),
                            cloud_config_bundle.clone(),
                            strict_config,
                            /*fallback_cwd*/ None,
                            managed_worktree.as_ref(),
                        )
                        .await;
                        local_settings = LocalSettings::from_layers(
                            &config.codex_home,
                            &config.config_layer_stack,
                        )?;
                        if let Some(session) = app_server.as_mut() {
                            let rules = config.config_layer_stack.requirements_toml();
                            session
                                .update_local_network_policy(rules.application.as_ref())
                                .await;
                        }
                        config
                    } else {
                        initial_config
                    },
                )
            })
            .await;
        match reloaded_config {
            Ok(Ok(config)) => config,
            Ok(Err(err)) | Err(err) => {
                shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                return Err(err.into());
            }
        }
    } else {
        initial_config
    };
    if app_server_target != AppServerTarget::Cloud {
        config.application_network_policy = launch_policy.clone();
    }
    startup_draft.apply_settings(&local_settings, config.cwd.as_path());
    if !(cli.resume_picker || cli.fork_picker || cli.agents_overview)
        && let Err(err) = startup_draft.show(&mut tui)
    {
        shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
        return Err(err.into());
    }

    let missing_session_exit =
        |id_str: &str,
         action: &str,
         tui: &mut Tui,
         terminal_restore_guard: &mut TerminalRestoreGuard| {
            error!("Error finding conversation path: {id_str}");
            terminal_restore_guard.restore_silently();
            let _ = tui.terminal.clear();
            Ok(AppExitInfo::fatal(format!(
                "No saved session found with ID {id_str}. Run `codex {action}` without an ID to choose from existing sessions."
            )))
        };

    crate::markdown_render::preferences::init(local_settings.tui.rendering);
    // Startup pickers need the current theme before selection can reload config.
    // Leave the one-time override initialization below to use the final config.
    if (cli.resume_picker || cli.fork_picker)
        && let Some(name) = local_settings.tui.theme.as_deref()
        && let Some(theme) =
            crate::render::highlight::resolve_theme_by_name(name, Some(config.codex_home.as_path()))
    {
        crate::render::highlight::set_syntax_theme(theme);
    }

    let use_fork = cli.fork_picker || cli.fork_last || cli.fork_session_id.is_some();
    // Pickers can borrow the live connection that owns the network policy.
    let picker_session = |server: &mut Option<AppServerSession>| match server {
        Some(session) if session.network_policy.is_some() => Some(session.request_view()),
        _ => server.take(),
    };
    let mut session_selection = if cli.agents_overview {
        resume_picker::SessionSelection::AgentsOverview
    } else if use_fork {
        if let Some(id_str) = cli.fork_session_id.as_deref() {
            let Some(startup_app_server) = app_server.as_mut() else {
                unreachable!("app server should be initialized for --fork <id>");
            };
            let lookup = startup_draft
                .run_until(
                    &mut tui,
                    lookup_startup_session_target(
                        crate::resume_picker::SessionPickerAction::Fork,
                        startup_app_server,
                        &config,
                        id_str,
                    ),
                )
                .await;
            let target_session = match lookup.map_err(color_eyre::Report::from).flatten() {
                Ok(result) => result,
                Err(err) => {
                    shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                    return Err(err);
                }
            };
            match target_session {
                Some(target_session) => resume_picker::SessionSelection::Fork(target_session),
                None => {
                    shutdown_app_server_if_present(app_server.take()).await;
                    return missing_session_exit(
                        id_str,
                        if cli.cloud.enabled {
                            "--cloud fork"
                        } else {
                            "fork"
                        },
                        &mut tui,
                        &mut terminal_restore_guard,
                    );
                }
            }
        } else if cli.fork_last {
            let filter_cwd = latest_session_cwd_filter(
                uses_remote_workspace,
                remote_cwd_override.as_deref(),
                &config,
                cli.fork_show_all,
            );
            let Some(startup_app_server) = app_server.as_mut() else {
                unreachable!("app server should be initialized for --fork --last");
            };
            let lookup = startup_draft
                .run_until(
                    &mut tui,
                    lookup_latest_session_target_with_app_server(
                        crate::resume_picker::SessionPickerAction::Fork,
                        startup_app_server,
                        &config,
                        filter_cwd,
                        /*include_non_interactive*/ false,
                    ),
                )
                .await;
            let target_session = match lookup {
                Ok(result) => result?,
                Err(err) => {
                    shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                    return Err(err.into());
                }
            };
            match target_session {
                Some(target_session) => resume_picker::SessionSelection::Fork(target_session),
                None => resume_picker::SessionSelection::StartFresh,
            }
        } else if cli.fork_picker {
            if let Err(err) = startup_draft.flush_pending_events(&mut tui).await {
                shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                return Err(err.into());
            }
            let Some(app_server) = picker_session(&mut app_server) else {
                unreachable!("app server should be initialized for --fork picker");
            };
            startup_account = None;
            let picker_local_settings = local_settings.clone().for_tui(&tui);
            match resume_picker::run_fork_picker_with_app_server(
                uses_remote_workspace_or_environment(&app_server_target, &environment_manager),
                &mut tui,
                &config,
                &picker_local_settings,
                cli.fork_show_all,
                app_server,
            )
            .await?
            {
                resume_picker::SessionSelection::Exit => {
                    terminal_restore_guard.restore_silently();
                    return Ok(AppExitInfo::default());
                }
                other => other,
            }
        } else {
            resume_picker::SessionSelection::StartFresh
        }
    } else if let Some(id_str) = cli.resume_session_id.as_deref() {
        let Some(startup_app_server) = app_server.as_mut() else {
            unreachable!("app server should be initialized for --resume <id>");
        };
        let lookup = startup_draft
            .run_until(
                &mut tui,
                lookup_startup_session_target(
                    resume_picker::SessionPickerAction::Resume,
                    startup_app_server,
                    &config,
                    id_str,
                ),
            )
            .await;
        let target_session = match lookup.map_err(color_eyre::Report::from).flatten() {
            Ok(result) => result,
            Err(err) => {
                shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                return Err(err);
            }
        };
        match target_session {
            Some(target_session) => resume_picker::SessionSelection::Resume(target_session),
            None => {
                shutdown_app_server_if_present(app_server.take()).await;
                return missing_session_exit(
                    id_str,
                    "resume",
                    &mut tui,
                    &mut terminal_restore_guard,
                );
            }
        }
    } else if cli.resume_last {
        let filter_cwd = latest_session_cwd_filter(
            uses_remote_workspace,
            remote_cwd_override.as_deref(),
            &config,
            cli.resume_show_all,
        );
        let Some(startup_app_server) = app_server.as_mut() else {
            unreachable!("app server should be initialized for --resume --last");
        };
        let lookup = startup_draft
            .run_until(
                &mut tui,
                lookup_latest_session_target_with_app_server(
                    crate::resume_picker::SessionPickerAction::Resume,
                    startup_app_server,
                    &config,
                    filter_cwd,
                    cli.resume_include_non_interactive,
                ),
            )
            .await;
        let target_session = match lookup {
            Ok(result) => result?,
            Err(err) => {
                shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                return Err(err.into());
            }
        };
        match target_session {
            Some(target_session) => resume_picker::SessionSelection::Resume(target_session),
            None => resume_picker::SessionSelection::StartFresh,
        }
    } else if cli.resume_picker {
        if let Err(err) = startup_draft.flush_pending_events(&mut tui).await {
            shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
            return Err(err.into());
        }
        let Some(app_server) = picker_session(&mut app_server) else {
            unreachable!("app server should be initialized for --resume picker");
        };
        startup_account = None;
        let picker_local_settings = local_settings.clone().for_tui(&tui);
        match resume_picker::run_resume_picker_with_app_server(
            uses_remote_workspace_or_environment(&app_server_target, &environment_manager),
            &mut tui,
            &config,
            &picker_local_settings,
            cli.resume_show_all,
            cli.resume_include_non_interactive,
            app_server,
        )
        .await?
        {
            resume_picker::SessionSelection::Exit => {
                terminal_restore_guard.restore_silently();
                return Ok(AppExitInfo::default());
            }
            other => other,
        }
    } else {
        resume_picker::SessionSelection::StartFresh
    };

    if let Err(err) = startup_draft.update_session_selection(&mut tui, &session_selection) {
        shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
        return Err(err.into());
    }

    if matches!(
        &session_selection,
        resume_picker::SessionSelection::Resume(_) | resume_picker::SessionSelection::Fork(_)
    ) && let Err(err) = startup_draft.flush_pending_events(&mut tui).await
    {
        shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
        return Err(err.into());
    }

    let current_cwd = config.cwd.clone();
    let fallback_cwd = match resolve_startup_resume_or_fork_cwd(
        backend_id,
        &mut tui,
        config.cwd.as_path(),
        &local_settings,
        app_server.as_mut(),
        &session_selection,
        cli.cwd.as_deref(),
        uses_remote_workspace,
        app_server_target != AppServerTarget::Cloud
            && uses_remote_workspace_or_environment(&app_server_target, &environment_manager),
    )
    .await
    {
        Ok(ResolveCwdOutcome::Continue(cwd)) => cwd,
        Ok(ResolveCwdOutcome::ContinueAfterPrompt(cwd)) => {
            // Another daemon client can change authentication while this prompt is open.
            startup_account = None;
            Some(cwd)
        }
        Ok(ResolveCwdOutcome::Exit) => {
            terminal_restore_guard.restore_silently();
            return Ok(AppExitInfo::default());
        }
        Err(err) => {
            terminal_restore_guard.restore_silently();
            return Err(err);
        }
    };

    if (cli.resume_picker || cli.fork_picker)
        && let Err(err) = startup_draft.show(&mut tui)
    {
        shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
        return Err(err.into());
    }

    let reload = match &session_selection {
        resume_picker::SessionSelection::Resume(_) | resume_picker::SessionSelection::Fork(_) => {
            Some((fallback_cwd, managed_worktree.as_ref()))
        }
        resume_picker::SessionSelection::StartFresh if cli.resume_picker || cli.fork_picker => {
            // A cancelled picker returns to the original launch context.
            Some((None, None))
        }
        _ => None,
    };
    if let Some((fallback_cwd, worktree)) = reload {
        config = match startup_draft
            .run_until(
                &mut tui,
                load_config_or_exit_with_fallback_cwd(
                    cli_kv_overrides.clone(),
                    overrides.clone(),
                    loader_overrides.clone(),
                    cloud_config_bundle.clone(),
                    strict_config,
                    fallback_cwd,
                    worktree,
                ),
            )
            .await
        {
            Ok(config) => config,
            Err(err) => {
                shutdown_startup_session(app_server.take(), &mut terminal_restore_guard).await;
                return Err(err.into());
            }
        };
        local_settings =
            LocalSettings::from_layers(&config.codex_home, &config.config_layer_stack)?;
    }
    if app_server_target != AppServerTarget::Cloud {
        config.application_network_policy = launch_policy.clone();
    }
    startup_draft.apply_settings(&local_settings, config.cwd.as_path());

    if config.model_provider_id != startup_model_provider {
        startup_account = None;
        if matches!(&app_server_target, AppServerTarget::Embedded) {
            // Rebuild the embedded server with the final local configuration.
            shutdown_app_server_if_present(app_server.take()).await;
        }
    }
    // A startup picker may consume its connection, but its selection keeps that backend.
    app_server_target.preserve_selected_backend(&session_selection);
    let mut app_server = match app_server {
        Some(app_server) => app_server,
        None => match startup_draft
            .run_until(
                &mut tui,
                connect(
                    &mut app_server_target,
                    &config,
                    &local_settings,
                    &cloud_config_bundle,
                ),
            )
            .await
        {
            Ok(Ok(app_server)) => {
                // A picker can replace the server; account reads belong to their original session.
                startup_account = None;
                AppServerSession::new(
                    backend_id,
                    app_server,
                    app_server_target.thread_params_mode(),
                )
                .with_local_codex_home(&config.codex_home)
                .with_remote_cwd_override(remote_cwd_override.clone())
            }
            Ok(Err(err)) => {
                terminal_restore_guard.restore_silently();
                return Err(err);
            }
            Err(err) => {
                terminal_restore_guard.restore_silently();
                return Err(err.into());
            }
        },
    };

    if let resume_picker::SessionSelection::Resume(target)
    | resume_picker::SessionSelection::Fork(target) = &session_selection
    {
        target.ensure_backend(app_server.backend_id())?;
    }

    if let resume_picker::SessionSelection::Resume(target) = &session_selection {
        let validation = startup_draft
            .run_until(
                &mut tui,
                session_resume::validate_resume_target(&mut app_server, target.thread_id),
            )
            .await;
        if let Err(err) = validation
            .map_err(color_eyre::Report::from)
            .and_then(|result| result)
        {
            shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
            return Err(err);
        }
    }

    // The shared overview does not open a workspace; session selection checks trust when needed.
    if !matches!(
        session_selection,
        resume_picker::SessionSelection::AgentsOverview
    ) && (!uses_remote_workspace || remote_cwd_override.is_some())
    {
        let resumed_thread = if matches!(app_server_target, AppServerTarget::LocalDaemon { .. })
            && let resume_picker::SessionSelection::Resume(target) = &session_selection
        {
            Some(
                startup_draft
                    .run_until(
                        &mut tui,
                        app_server.thread_read(target.thread_id, /*include_turns*/ false),
                    )
                    .await??,
            )
        } else {
            None
        };
        let trust_cwd = remote_cwd_override
            .as_deref()
            .unwrap_or(config.cwd.as_path());
        let consent = onboarding::onboarding_screen::check_directory_trust(
            &mut tui,
            &app_server,
            &config,
            &app_server_target,
            trust_cwd,
            onboarding::DirectoryTrustOptions {
                resumed_thread: resumed_thread.as_ref(),
                cancel: Some(onboarding::TrustCancelAction::StartupOverview),
                ..Default::default()
            },
            Some(&mut startup_draft),
        )
        .await;
        let consent = match consent {
            Ok(consent) => consent,
            Err(err) => {
                shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
                return Err(err);
            }
        };
        startup_account = None;
        if consent.directory_trust_persisted && !uses_remote_workspace {
            let previous_provider = config.model_provider_id.clone();
            config = load_config_or_exit_with_fallback_cwd(
                cli_kv_overrides.clone(),
                overrides.clone(),
                loader_overrides.clone(),
                cloud_config_bundle.clone(),
                strict_config,
                Some(config.cwd.to_path_buf()),
                managed_worktree.as_ref(),
            )
            .await;
            local_settings =
                LocalSettings::from_layers(&config.codex_home, &config.config_layer_stack)?;
            if app_server_target != AppServerTarget::Cloud {
                config.application_network_policy = launch_policy.clone();
            }
            if config.model_provider_id != previous_provider
                && matches!(app_server_target, AppServerTarget::Embedded)
            {
                app_server.shutdown().await?;
                // Keep the reconnect off the poll frame shared with later session transitions.
                let client = boxed_future!(startup_draft.run_until(
                    &mut tui,
                    connect(
                        &mut app_server_target,
                        &config,
                        &local_settings,
                        &cloud_config_bundle
                    ),
                ))
                .await??;
                app_server = AppServerSession::new(
                    backend_id,
                    client,
                    app_server_target.thread_params_mode(),
                )
                .with_local_codex_home(&config.codex_home);
            }
            #[cfg(target_os = "windows")]
            {
                trust_decision_was_made = true;
            }
        } else if consent.should_exit {
            // Startup cannot return to the overview's reconnect loop until bootstrap completes.
            if let codex_app_server_client::AppServerRequestHandle::Remote(handle) =
                app_server.request_handle()
                && handle.is_closed()
            {
                shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
                color_eyre::eyre::bail!(onboarding::SETUP_CONNECTION_LOST);
            }
            if !uses_remote_workspace {
                config = load_config_or_exit_with_fallback_cwd(
                    cli_kv_overrides.clone(),
                    overrides.clone(),
                    loader_overrides.clone(),
                    cloud_config_bundle.clone(),
                    strict_config,
                    Some(current_cwd.to_path_buf()),
                    managed_worktree.as_ref(),
                )
                .await;
                local_settings =
                    LocalSettings::from_layers(&config.codex_home, &config.config_layer_stack)?;
            }
            session_selection = resume_picker::SessionSelection::AgentsOverview;
            cli.prompt = None;
            cli.images.clear();
            startup_draft.update_session_selection(&mut tui, &session_selection)?;
        }
    }
    if app_server_target != AppServerTarget::Cloud {
        config.application_network_policy = launch_policy;
    }
    startup_draft.apply_settings(&local_settings, config.cwd.as_path());

    let statsig = if matches!(app_server_target, AppServerTarget::Embedded) {
        codex_statsig::StatsigRuntime::current()
    } else if config.statsig_enabled()
        && config
            .config_layer_stack
            .ensure_config_server_applied()
            .is_ok()
    {
        let identity = if matches!(app_server_target, AppServerTarget::Remote { .. }) {
            // Remote workspace config skips local login requirements.
            crate::legacy_core::config::StatsigHostIdentity::Installation
        } else {
            // Defer reloading credentials and policy after account changes in another process.
            crate::legacy_core::config::StatsigHostIdentity::LocalAccount
        };
        let mut config = config.clone();
        config.analytics_enabled = analytics_enabled;
        if app_server_target == AppServerTarget::Cloud {
            codex_app_server_client::EmbeddedNetworkPolicy::default().activate(&mut config);
        }
        config
            .start_statsig(crate::legacy_core::config::StatsigSurface::Tui, identity)
            .await
    } else {
        None
    };

    let display = &local_settings.tui;
    // Count launches that reach final config resolution, regardless of screen policy.
    if tui.terminal_size_tags.analytics_enabled
        && let Some(metrics) = codex_otel::global()
    {
        let _ = metrics.counter(
            "codex.tui.fullscreen_transcript",
            /*inc*/ 1,
            &[("enabled", &display.fullscreen_transcript.to_string())],
        );
        let _ = metrics.counter(
            "codex.tui.collapse_turn_details",
            /*inc*/ 1,
            &[("enabled", &display.collapse_turn_details.to_string())],
        );
    }

    // Cloud configuration and session selection can change screen policy after first paint.
    let use_alt_screen = determine_alt_screen_mode(
        cli.no_alt_screen,
        display.alternate_screen,
        tui.prefer_inline_screen,
    );
    let mode = crate::transcript_mode::TranscriptMode::resolve(
        display.fullscreen_transcript,
        use_alt_screen,
    );
    if use_alt_screen != tui.is_alt_screen_enabled() || mode.is_owned() != tui.is_owned_screen() {
        std::io::stdout().sync_update(|_| {
            tui.set_alt_screen_enabled(use_alt_screen);
            tui.set_owned_screen(mode.is_owned())?;
            startup_draft.redraw_if_visible(&mut tui)
        })??;
    }

    let local_settings = local_settings.for_tui(&tui);
    crate::markdown_render::preferences::init(local_settings.tui.rendering);
    crate::markdown_render::preferences::set_document_links(
        local_settings.workspace_enabled(&config)
            && app_server_target.thread_params_mode() != ThreadParamsMode::Cloud,
    );
    // Configure syntax highlighting theme from the final config — onboarding
    // and resume/fork can both reload config with a different tui_theme, so
    // this must happen after the last possible reload.
    if let Some(w) = crate::render::highlight::set_theme_override(
        local_settings.tui.theme.clone(),
        find_codex_home().ok().map(AbsolutePathBuf::into_path_buf),
    ) {
        config.startup_warnings.push(w);
    }

    set_default_client_residency_requirement(config.enforce_residency.value());
    let is_first_run = config.active_project.trust_level.is_none();
    #[cfg(target_os = "windows")]
    let should_prompt_windows_sandbox_nux_at_startup = trust_decision_was_made;
    #[cfg(not(target_os = "windows"))]
    let should_prompt_windows_sandbox_nux_at_startup = false;

    if matches!(
        session_selection,
        resume_picker::SessionSelection::StartFresh
    ) && (cli.resume_last || cli.resume_picker || cli.resume_session_id.is_some())
        && cli.initial_approval_preset.is_none()
        && let Some(warning) = add_dir_warning_message(
            &cli.add_dir,
            &config.permissions.effective_permission_profile(),
            config.cwd.as_path(),
        )
    {
        color_eyre::eyre::bail!("Error adding directories: {warning}");
    }
    let initial_permission_config = if let Some(preset) = &cli.initial_approval_preset {
        let resuming = matches!(
            session_selection,
            resume_picker::SessionSelection::Resume(_)
        );
        // Only a failed --last lookup should reject StartFresh. Esc requests it explicitly.
        if cli.resume_last && !resuming {
            color_eyre::eyre::bail!("No conversation selected to resume with --approve-for-me.");
        }
        if resuming && app_server.thread_params_mode() != ThreadParamsMode::Embedded {
            return Err(color_eyre::eyre::eyre!(
                "Permission overrides are not supported when resuming a remote task."
            ));
        }
        // Resolve the preset under the destination's trust and managed requirements.
        // Keep it out of the launch config used by /new and subsequent /resume commands.
        let mut scoped_overrides = overrides.clone();
        if preset.overrides_root_permissions {
            scoped_overrides.sandbox_mode = None;
            scoped_overrides.approval_policy = None;
        }
        let scoped_config = startup_draft
            .run_until(
                &mut tui,
                load_config_with_worktree_source_policy(
                    preset
                        .config
                        .parse_overrides()
                        .map_err(color_eyre::Report::msg)?,
                    scoped_overrides,
                    loader_overrides.clone(),
                    cloud_config_bundle.clone(),
                    strict_config,
                    Some(config.cwd.to_path_buf()),
                    managed_worktree.as_ref(),
                ),
            )
            .await??;
        if let Some(warning) = add_dir_warning_message(
            &cli.add_dir,
            &scoped_config.permissions.effective_permission_profile(),
            scoped_config.cwd.as_path(),
        ) {
            return Err(color_eyre::eyre::eyre!(
                "Error adding directories: {warning}"
            ));
        }
        Some(Box::new(scoped_config))
    } else {
        None
    };

    let Cli {
        prompt,
        shared,
        daemon_cli_executable,
        terminal_resume,
        ..
    } = cli;
    tui.terminal_resume = terminal_resume.map(terminal_resume::Reporter::new);
    let images = shared.into_inner().images;

    // Persistent app-server resumes may attach to an already-running thread,
    // where resume config overrides are ignored.
    let is_persistent_resume = !matches!(&app_server_target, AppServerTarget::Embedded)
        && matches!(
            &session_selection,
            resume_picker::SessionSelection::Resume(_)
        );
    let bypass_hook_trust_for_startup_review = config.bypass_hook_trust && !is_persistent_resume;
    let hooks_request_handle = app_server.request_handle();
    let hooks_cwd = config.cwd.to_path_buf();
    let server_owned_fresh_bootstrap = app::startup_bootstrap::uses_server_owned_fresh_bootstrap(
        &session_selection,
        &loader_overrides,
    );
    // Connected servers resolve their own provider; the local config may differ.
    let check_gov_cloud_guidance = config.notices.hide_gov_cloud_guidance != Some(true)
        && (config.model_provider.is_amazon_bedrock()
            || !matches!(app_server_target, AppServerTarget::Embedded));
    let guidance_request_handle = app_server.request_handle();
    let gateway_sign_in = async {
        if !uses_remote_workspace
            && let Some(prompt) = startup_draft
                .run_until(
                    &mut tui,
                    device_login::start_if_needed(
                        &mut app_server,
                        &session_selection,
                        &config,
                        device_login::prefer_device_login(),
                    ),
                )
                .await??
        {
            startup_draft.flush_pending_events(&mut tui).await?;
            onboarding::onboarding_screen::run_gateway_device_login(
                &mut tui,
                &mut app_server,
                prompt,
            )
            .await?;
        }
        Ok::<_, color_eyre::Report>(())
    }
    .await;
    if let Err(err) = gateway_sign_in {
        shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
        return Err(err);
    }
    let startup_prefetch_started_at = Instant::now();
    // Fetch the catalog alongside hooks/list. Fresh starts choose the model after config/read.
    app_server
        .model_provider_override
        .clone_from(&overrides.model_provider);
    app_server.prefetch_model_list(&config);
    let startup_prefetch = startup_draft
        .run_until(&mut tui, async {
            tokio::join!(
                async {
                    if server_owned_fresh_bootstrap {
                        return Ok::<_, color_eyre::Report>(None);
                    }
                    let bootstrap = match startup_account {
                        Some(account) => app_server.bootstrap_with_account(&config, account).await,
                        None => app_server.bootstrap(&config).await,
                    }?;
                    Ok(Some(bootstrap))
                },
                load_startup_hooks_review_entry(hooks_request_handle, hooks_cwd),
                async {
                    check_gov_cloud_guidance && check_gov_cloud(guidance_request_handle).await
                },
            )
        })
        .await;
    let (startup_bootstrap, startup_hooks_entry, show_gov_cloud_guidance) = match startup_prefetch {
        Ok(startup_prefetch) => startup_prefetch,
        Err(err) => {
            shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
            return Err(err.into());
        }
    };
    if let Err(err) = startup_draft.flush_pending_events(&mut tui).await {
        shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
        return Err(err.into());
    }
    let startup_bootstrap = match startup_bootstrap {
        Ok(startup) => startup,
        Err(err) => {
            shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
            return Err(err);
        }
    };
    let startup_elapsed_before_app = startup_prefetch_started_at.elapsed();
    if show_gov_cloud_guidance {
        if let Err(err) = run_gov_cloud_guidance(&mut tui).await {
            shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
            return Err(err);
        }
        if let Err(err) = ConfigEditsBuilder::for_config(&config)
            .with_edits([ConfigEdit::SetPath {
                segments: vec!["notice".into(), "hide_gov_cloud_guidance".into()],
                value: toml_edit::value(true),
            }])
            .apply()
            .await
        {
            tracing::warn!(%err, "Failed to save GovCloud guidance acknowledgment");
        }
    }
    let startup_hooks_review = maybe_run_startup_hooks_review(
        &mut app_server,
        &mut tui,
        &local_settings,
        bypass_hook_trust_for_startup_review,
        startup_hooks_entry,
    )
    .await;
    let startup_hooks_browser = match startup_hooks_review {
        Err(err) => {
            shutdown_startup_session(Some(app_server), &mut terminal_restore_guard).await;
            return Err(err);
        }
        Ok(StartupHooksReviewOutcome::Continue) => None,
        Ok(StartupHooksReviewOutcome::OpenHooksBrowser(data)) => Some(data),
    };

    let mut initial_backends = app::backend_sessions::InitialBackendSessions::singleton(app_server);
    if cfg!(any(target_os = "macos", target_os = "linux", windows))
        && config.features.enabled(Feature::TuiMultiBackend)
        && cloud_preview_available
        && !workload_identity_selected
        && config
            .config_layer_stack
            .requirements_toml()
            .config_server
            .is_none()
    {
        let cloud_config = config.clone();
        let loader_overrides = loader_overrides.clone();
        // Local startup never waits for optional discovery. The event loop owns the lookup
        // until the existing managed-policy deadline, or drops it when this session exits.
        initial_backends.discover_cloud = Some(Box::new(move || {
            let cloud_config = cloud_config.clone();
            let loader_overrides = loader_overrides.clone();
            boxed_future!(async move {
                let client = cloud_backend::connect_cli(
                    &cloud_config,
                    loader_overrides,
                    strict_config,
                    codex_cloud_config::managed_config_bundle_loader_for_auth,
                )
                .await
                .ok()?;
                Some(Box::new((client, cloud_config)))
            })
        }));
    }

    // Keep the large event-loop future out of the enclosing startup futures so session
    // transitions have enough stack headroom to rebuild configuration and the chat widget.
    let mut daemon_update_task = None;
    let app_result = boxed_future!(App::run(
        &mut tui,
        initial_backends,
        config,
        local_settings,
        statusline_metrics,
        log_user_prompt,
        current_cwd.to_path_buf(),
        backend_preference_context,
        cli_kv_overrides.clone(),
        overrides.clone(),
        loader_overrides.clone(),
        cloud_config_bundle,
        prompt,
        images,
        session_selection,
        initial_permission_config,
        feedback,
        tui_log_dir,
        is_first_run,
        should_prompt_windows_sandbox_nux_at_startup,
        app_server_target,
        environment_manager,
        startup_elapsed_before_app,
        startup_bootstrap,
        startup_hooks_browser,
        daemon_startup_warning,
        managed_daemon,
        &mut daemon_update_task,
        startup_draft,
        managed_worktree,
        daemon_cli_executable,
    ))
    .await;

    terminal_restore_guard.restore_silently();
    // Finish any in-flight updater launch with terminal input already restored.
    if let Some(task) = daemon_update_task {
        let _ = task.await;
    }
    codex_statsig::StatsigRuntime::finish(statsig).await;
    // ignore error when collecting usage – report underlying error instead
    app_result
}

fn report_restore_error(result: color_eyre::Result<()>) {
    if let Err(err) = result {
        let _ = writeln!(
            std::io::stderr().lock(),
            "failed to restore terminal. Run `reset` or restart your terminal to recover: {err}"
        );
    }
}

struct TerminalRestoreGuard {
    active: bool,
    events: Option<Arc<tui::EventBroker>>,
}

impl TerminalRestoreGuard {
    fn new() -> Self {
        Self {
            active: true,
            events: None,
        }
    }

    fn restore(&mut self) -> color_eyre::Result<()> {
        if self.active {
            tui::restore_after_exit_with_events(self.events.take().as_deref())?;
            self.active = false;
        }
        Ok(())
    }

    fn restore_silently(&mut self) {
        report_restore_error(self.restore());
        self.active = false;
    }
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        self.restore_silently();
    }
}

/// Determine whether to use the terminal's alternate screen buffer.
///
/// - If `--no-alt-screen` is explicitly passed, always disable alternate screen
/// - Otherwise, respect the `tui.alternate_screen` config setting:
///   - `always`: Use alternate screen
///   - `never`: Inline mode only, preserves scrollback
///   - `auto` (default): Use native scrollback when the SSH terminal probe requests it
fn determine_alt_screen_mode(
    no_alt_screen: bool,
    tui_alternate_screen: AltScreenMode,
    prefer_inline_screen: bool,
) -> bool {
    if no_alt_screen {
        return false;
    }

    match tui_alternate_screen {
        AltScreenMode::Always => true,
        AltScreenMode::Never => false,
        AltScreenMode::Auto => !prefer_inline_screen,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginStatus {
    AuthMode(AuthMode),
    NotAuthenticated,
}

/// Reads the account once to determine login status and preserve the response for bootstrap.
async fn get_login_status(
    app_server: &mut AppServerSession,
    config: &Config,
) -> color_eyre::Result<(LoginStatus, GetAccountResponse)> {
    let account = app_server.read_startup_account(config).await?;
    let login_status = match &account.account {
        Some(AppServerAccount::ApiKey {}) => LoginStatus::AuthMode(AuthMode::ApiKey),
        Some(AppServerAccount::Chatgpt { .. }) => LoginStatus::AuthMode(AuthMode::Chatgpt),
        Some(AppServerAccount::AmazonBedrock { .. } | AppServerAccount::Gcp {}) | None => {
            LoginStatus::NotAuthenticated
        }
    };
    Ok((login_status, account))
}

async fn load_config_or_exit(
    cli_kv_overrides: Vec<(String, toml::Value)>,
    overrides: ConfigOverrides,
    loader_overrides: LoaderOverrides,
    cloud_config_bundle: CloudConfigBundleLoader,
    strict_config: bool,
) -> Config {
    load_config_or_exit_with_fallback_cwd(
        cli_kv_overrides,
        overrides,
        loader_overrides,
        cloud_config_bundle,
        strict_config,
        /*fallback_cwd*/ None,
        /*worktree*/ None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn load_config_or_exit_with_fallback_cwd(
    cli_kv_overrides: Vec<(String, toml::Value)>,
    overrides: ConfigOverrides,
    loader_overrides: LoaderOverrides,
    cloud_config_bundle: CloudConfigBundleLoader,
    strict_config: bool,
    fallback_cwd: Option<PathBuf>,
    worktree: Option<&ManagedTuiWorktree>,
) -> Config {
    #[allow(clippy::print_stderr)]
    match load_config_with_worktree_source_policy(
        cli_kv_overrides,
        overrides,
        loader_overrides,
        cloud_config_bundle,
        strict_config,
        fallback_cwd,
        worktree,
    )
    .await
    {
        Ok(config) => config,
        Err(err) => {
            restore_terminal_before_fatal_exit();
            eprintln!("Error loading configuration: {err}");
            if let Some(worktree) = worktree {
                worktree.report_startup_failure();
            }
            std::process::exit(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn load_config_with_worktree_source_policy(
    cli_kv_overrides: Vec<(String, toml::Value)>,
    overrides: ConfigOverrides,
    loader_overrides: LoaderOverrides,
    cloud_config_bundle: CloudConfigBundleLoader,
    strict_config: bool,
    fallback_cwd: Option<PathBuf>,
    worktree: Option<&ManagedTuiWorktree>,
) -> std::io::Result<Config> {
    let config = ConfigBuilder::default()
        .cli_overrides(cli_kv_overrides.clone())
        .harness_overrides(overrides)
        .loader_overrides(loader_overrides.clone())
        .strict_config(strict_config)
        .cloud_config_bundle(cloud_config_bundle.clone())
        .fallback_cwd(fallback_cwd)
        .build()
        .await
        .map_err(std::io::Error::other)?;
    if let Some(worktree) = worktree {
        worktree
            .check_source_policy(
                &cli_kv_overrides,
                &config.codex_home,
                &loader_overrides,
                &cloud_config_bundle,
                strict_config,
            )
            .await?;
    }
    Ok(config)
}

#[allow(clippy::print_stderr)]
async fn load_bootstrap_config_or_exit(
    codex_home: &Path,
    cwd: Option<&AbsolutePathBuf>,
    cli_kv_overrides: Vec<(String, codex_config::TomlValue)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
) -> ConfigTomlLoadResult {
    match load_config_toml_with_layer_stack(
        codex_home,
        cwd,
        cli_kv_overrides,
        codex_config::ConfigLoadOptions {
            loader_overrides,
            strict_config,
            cloud_config_bundle,
        },
    )
    .await
    {
        Ok(config_toml) => config_toml,
        Err(err) => {
            restore_terminal_before_fatal_exit();
            let config_error = err
                .get_ref()
                .and_then(|err| err.downcast_ref::<ConfigLoadError>())
                .map(ConfigLoadError::config_error);
            if let Some(config_error) = config_error {
                eprintln!(
                    "Error loading config.toml:\n{}",
                    format_config_error_with_source(config_error)
                );
            } else {
                eprintln!("Error loading config.toml: {err}");
            }
            std::process::exit(1);
        }
    }
}

fn should_show_onboarding(
    login_status: LoginStatus,
    requires_openai_auth: bool,
    show_trust_screen: bool,
) -> bool {
    if show_trust_screen {
        return true;
    }

    should_show_login_screen(login_status, requires_openai_auth)
}

fn should_show_login_screen(login_status: LoginStatus, requires_openai_auth: bool) -> bool {
    // Only show the login screen for providers that actually require OpenAI auth
    // (OpenAI or equivalents). For OSS/other providers, skip login entirely.
    if !requires_openai_auth {
        return false;
    }

    login_status == LoginStatus::NotAuthenticated
}

fn should_show_provider_setup_wizard(
    login_status: LoginStatus,
    requires_openai_auth: bool,
    config: &Config,
    app_server_target: &AppServerTarget,
    feature: Feature,
) -> bool {
    let supported_target = match app_server_target {
        AppServerTarget::Embedded => true,
        AppServerTarget::LocalDaemon { .. } => feature == Feature::BedrockSetupWizard,
        AppServerTarget::Remote { .. } | AppServerTarget::Cloud => false,
    };
    supported_target
        && should_show_login_screen(login_status, requires_openai_auth)
        && config.features.enabled(feature)
        && (feature != Feature::GatewaySetupWizard
            || config
                .config_layer_stack
                .required_model_provider()
                .is_none())
        && config.model_provider_id == "openai"
        && config
            .auth_config()
            .is_login_method_allowed(ForcedLoginMethod::Api)
}

mod daemon_recovery;
mod daemon_startup;
mod daemon_telemetry;

#[cfg(test)]
#[path = "lib_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) use tests::test_backend;
#[cfg(test)]
pub(crate) use tests::test_support;
