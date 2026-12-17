// - In the default output mode, it is paramount that the only thing written to
//   stdout is the final message (if any).
// - In --json mode, stdout must be valid JSONL, one event per line.
// For both modes, any other output must be written to stderr.
#![recursion_limit = "256"]
#![deny(clippy::print_stdout)]

mod approval_warning;
mod cli;
mod conversation_options;
mod daybreak;
mod event_processor;
mod event_processor_with_human_output;
pub(crate) mod event_processor_with_jsonl_output;
pub(crate) mod exec_events;
mod launch_flags;
mod mcp_log_filter;
mod remote;
mod worktree;

pub use cli::Cli;
pub use cli::Command;
pub use cli::ReviewArgs;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
use codex_app_server_client::EnvironmentManager;
use codex_app_server_client::ExecServerRuntimeOptions;
use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_client::InProcessClientStartArgs;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ConfigWarningNotification;
use codex_app_server_protocol::GetAuthStatusParams;
use codex_app_server_protocol::GetAuthStatusResponse;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::McpServerElicitationAction;
use codex_app_server_protocol::McpServerElicitationRequest;
use codex_app_server_protocol::McpServerElicitationRequestResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ReviewStartParams;
use codex_app_server_protocol::ReviewStartResponse;
use codex_app_server_protocol::ReviewTarget as ApiReviewTarget;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::Thread as AppServerThread;
use codex_app_server_protocol::ThreadForkParams;
use codex_app_server_protocol::ThreadForkResponse;
use codex_app_server_protocol::ThreadGoalStatus;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadItemsListCursor;
use codex_app_server_protocol::ThreadItemsListParams;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSortKey;
use codex_app_server_protocol::ThreadSource;
use codex_app_server_protocol::ThreadSourceKind;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStartedNotification;
use codex_arg0::Arg0DispatchPaths;
use codex_cloud_config::managed_config_bundle_loader_for_storage;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLoadError;
use codex_config::ConfigLoadOptions;
use codex_config::LoaderOverrides;
use codex_config::format_config_error_with_source;
use codex_core::StateDbHandle;
use codex_core::check_execpolicy_for_warnings;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::ConfigTomlLoadResult;
use codex_core::config::bootstrap_auth_config;
use codex_core::config::edit::ConfigEditsBuilder;
use codex_core::config::find_codex_home;
use codex_core::config::load_config_toml_with_layer_stack;
use codex_core::config::resolve_oss_provider;
use codex_core::config::resolve_profile_v2_config_path;
use codex_core::find_thread_meta_by_name_str;
use codex_core::format_exec_policy_error_with_source;
use codex_core::path_utils;
use codex_core::read_session_meta_line;
use codex_features::Feature;
use codex_feedback::CodexFeedback;
use codex_git_utils::get_git_repo_root;
use codex_history::RolloutItem;
use codex_history::RolloutLine;
use codex_login::default_client::set_default_client_residency_requirement;
use codex_login::default_client::set_default_originator;
use codex_login::enforce_login_restrictions;
use codex_login::is_workload_identity_selected;
use codex_model_provider_info::LMSTUDIO_OSS_PROVIDER_ID;
use codex_model_provider_info::OLLAMA_OSS_PROVIDER_ID;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_otel::set_parent_from_context;
use codex_otel::traceparent_context_from_env;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_MCP_TOOL_CALL;
use codex_protocol::mcp_approval_meta::CANCELLATION_REASON_KEY;
use codex_protocol::mcp_approval_meta::McpApprovalCancellationReason;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::ReviewRequest;
use codex_protocol::protocol::ReviewTarget;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_existing_preserving_symlinks;
use codex_utils_cli::SharedCliOptions;
use codex_utils_oss::ensure_oss_provider_ready;
use codex_utils_oss::get_default_model_for_oss_provider;
use codex_utils_path_uri::LegacyAppPathString;
use codex_worktree::CreateWorktree;
use codex_worktree::WorktreeManager;
use codex_worktree::WorktreeSettings;
pub use conversation_options::ConversationOptions;
use event_processor_with_human_output::EventProcessorWithHumanOutput;
pub use event_processor_with_jsonl_output::CodexStatus;
pub use event_processor_with_jsonl_output::CollectedThreadEvents;
pub use event_processor_with_jsonl_output::EventProcessorWithJsonOutput;
pub use exec_events::AgentMessageItem;
pub use exec_events::CollabAgentState;
pub use exec_events::CollabAgentStatus;
pub use exec_events::CollabTool;
pub use exec_events::CollabToolCallItem;
pub use exec_events::CollabToolCallStatus;
pub use exec_events::CommandExecutionItem;
pub use exec_events::CommandExecutionStatus;
pub use exec_events::ErrorItem;
pub use exec_events::ErrorSeverity;
pub use exec_events::FileChangeItem;
pub use exec_events::FileUpdateChange;
pub use exec_events::ItemCompletedEvent;
pub use exec_events::ItemStartedEvent;
pub use exec_events::ItemUpdatedEvent;
pub use exec_events::McpToolCallItem;
pub use exec_events::McpToolCallItemError;
pub use exec_events::McpToolCallItemResult;
pub use exec_events::McpToolCallStatus;
pub use exec_events::PatchApplyStatus;
pub use exec_events::PatchChangeKind;
pub use exec_events::ReasoningItem;
pub use exec_events::SubAgentActivityKind;
pub use exec_events::ThreadErrorEvent;
pub use exec_events::ThreadEvent;
pub use exec_events::ThreadItem as ExecThreadItem;
pub use exec_events::ThreadItemDetails;
pub use exec_events::ThreadStartedEvent;
pub use exec_events::TodoItem;
pub use exec_events::TodoListItem;
pub use exec_events::TurnCompletedEvent;
pub use exec_events::TurnFailedEvent;
pub use exec_events::TurnStartedEvent;
pub use exec_events::Usage;
pub use exec_events::WebSearchItem;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::IsTerminal;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use supports_color::Stream;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::Instrument;
use tracing::error;
use tracing::field;
use tracing::info;
use tracing::info_span;
use tracing::warn;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;
use uuid::Uuid;

use crate::cli::Command as ExecCommand;
use crate::event_processor::EventProcessor;

const DEFAULT_ANALYTICS_ENABLED: bool = true;
const EXEC_DEFAULT_LOG_FILTER: &str =
    "error,codex_mcp_startup=warn,opentelemetry_sdk=off,opentelemetry_otlp=off";

enum InitialOperation {
    ForkOnly,
    UserTurn {
        items: Vec<UserInput>,
        output_schema: Option<Value>,
    },
    Review {
        review_request: ReviewRequest,
    },
}

enum StdinPromptBehavior {
    /// Read stdin only when there is no positional prompt, which is the legacy
    /// `codex exec` behavior for `codex exec` with piped input.
    RequiredIfPiped,
    /// Always treat stdin as the prompt, used for the explicit `codex exec -`
    /// sentinel and similar forced-stdin call sites.
    Forced,
    /// If stdin is piped alongside a positional prompt, treat stdin as
    /// additional context to append rather than as the primary prompt.
    OptionalAppend,
}

struct RequestIdSequencer {
    next: i64,
}

impl RequestIdSequencer {
    fn new() -> Self {
        Self { next: 1 }
    }

    fn next(&mut self) -> RequestId {
        let id = self.next;
        self.next += 1;
        RequestId::Integer(id)
    }
}

struct ExecRunArgs {
    override_saved_summary: bool,
    in_process_start_args: InProcessClientStartArgs,
    state_db: Option<StateDbHandle>,
    command: Option<ExecCommand>,
    config: Config,
    overrides: ConfigOverrides,
    daybreak_override: Option<bool>,
    dangerously_bypass_approvals_and_sandbox: bool,
    exec_span: tracing::Span,
    images: Vec<PathBuf>,
    json_mode: bool,
    last_message_file: Option<PathBuf>,
    model_provider: Option<String>,
    managed_worktree: Option<ManagedExecWorktree>,
    oss: bool,
    output_schema_path: Option<PathBuf>,
    prompt: Option<String>,
    skip_git_repo_check: bool,
    stderr_with_ansi: bool,
    thread_source: ThreadSource,
    cyber_access_program: Option<codex_app_server_protocol::CyberAccessProgram>,
}

struct ManagedExecWorktree {
    manager: WorktreeManager,
    checkout: PathBuf,
    source_cwd: PathBuf,
}

impl ManagedExecWorktree {
    fn unused_checkout_error(&self, message: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "{message}; unused checkout at {} remains. Remove it manually with `git worktree remove` when safe",
            self.checkout.display()
        )
    }
}

fn exec_root_span() -> tracing::Span {
    info_span!(
        "codex.exec",
        otel.kind = "internal",
        thread.id = field::Empty,
        turn.id = field::Empty,
    )
}

fn exec_stderr_env_filter() -> (EnvFilter, Option<mcp_log_filter::McpWorkerFilter>) {
    // OTEL export is best-effort; keep exporter self-diagnostics out of
    // headless command output unless the caller opts in with RUST_LOG.
    match EnvFilter::try_from_default_env() {
        Ok(filter) => (filter, None),
        Err(_) => (
            EnvFilter::try_new(EXEC_DEFAULT_LOG_FILTER).unwrap_or_else(|_| EnvFilter::new("error")),
            Some(mcp_log_filter::McpWorkerFilter),
        ),
    }
}

pub async fn run_main(mut cli: Cli, arg0_paths: Arg0DispatchPaths) -> anyhow::Result<()> {
    cli.apply_launch_flags()?;
    cli.apply_conversation_options()?;
    let use_memories = cli.memory_preference()?;
    remote::validate_cloud(&cli)?;
    if let Some(endpoint) = codex_app_server_client::resolve_remote_endpoint(
        cli.remote.clone(),
        cli.remote_auth_token_env.clone(),
    )? {
        return remote::run(cli, endpoint).await;
    }
    if cli.trust && cli.ignore_user_config {
        anyhow::bail!(
            "--trust cannot be combined with --ignore-user-config: saved project trust decisions must be checked"
        );
    }
    if let Err(err) = set_default_originator("codex_exec".to_string()) {
        tracing::warn!(?err, "Failed to set codex exec originator override {err:?}");
    }

    let Cli {
        memory: _,
        new_conversation: _,
        launch_flags: _,
        prompt_options: _,
        conversation,
        mut command,
        remote: _,
        remote_auth_token_env: _,
        cloud,
        strict_config,
        shared,
        thread_source,
        cyber_access_program,
        skip_git_repo_check,
        trust,
        ephemeral,
        ignore_user_config,
        ignore_rules,
        color,
        last_message_file,
        json: json_mode,
        prompt,
        output_schema: output_schema_path,
        mut config_overrides,
        root_auto_review: _,
    } = cli;
    if output_schema_path.is_some() && matches!(command, Some(ExecCommand::Review(_))) {
        anyhow::bail!(
            "--output-schema is not supported with `codex exec review`. Use `codex exec --output-schema` with a review prompt instead."
        );
    }
    if cyber_access_program.is_some() {
        match command.as_ref() {
            Some(ExecCommand::Review(_)) => {
                anyhow::bail!("--cyber-access-program is not supported with `codex exec review`");
            }
            Some(ExecCommand::Fork(args)) if args.prompt.is_none() && prompt.is_none() => {
                anyhow::bail!("Forking with --cyber-access-program requires a prompt");
            }
            Some(ExecCommand::Resume(_) | ExecCommand::Fork(_)) | None => {}
        }
    }
    let mut shared = shared.into_inner();
    if !ignore_user_config {
        shared.override_usage.warn_about_server_options();
    }
    shared.take_auto_review_config_overrides(&mut config_overrides);
    let SharedCliOptions {
        override_usage,
        images,
        model: model_cli_arg,
        oss,
        oss_provider,
        config_profile_v2,
        sandbox_mode: sandbox_mode_cli_arg,
        auto_review: _,
        dangerously_bypass_approvals_and_sandbox,
        bypass_hook_trust,
        cwd,
        mut add_dir,
        worktree,
    } = shared;

    if worktree {
        if ignore_user_config {
            anyhow::bail!("--worktree cannot be combined with --ignore-user-config");
        }
        if ephemeral {
            anyhow::bail!("--worktree cannot be combined with --ephemeral");
        }
        match command.as_ref() {
            Some(ExecCommand::Resume(_)) => {
                anyhow::bail!("--worktree is not supported with `codex exec resume`");
            }
            Some(ExecCommand::Review(_)) => {
                anyhow::bail!("--worktree is not supported with `codex exec review`");
            }
            Some(ExecCommand::Fork(_)) | None => {}
        }
    }

    let (_stdout_with_ansi, stderr_with_ansi) = match color {
        cli::Color::Always => (true, true),
        cli::Color::Never => (false, false),
        cli::Color::Auto => (
            supports_color::on_cached(Stream::Stdout).is_some(),
            supports_color::on_cached(Stream::Stderr).is_some(),
        ),
    };
    let (stderr_env_filter, mcp_worker_filter) = exec_stderr_env_filter();
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(stderr_with_ansi)
        .with_writer(std::io::stderr)
        .with_filter(mcp_worker_filter)
        .with_filter(stderr_env_filter);

    let sandbox_mode = if dangerously_bypass_approvals_and_sandbox {
        Some(SandboxMode::DangerFullAccess)
    } else {
        sandbox_mode_cli_arg.map(Into::<SandboxMode>::into)
    };

    // Parse `-c` overrides from the CLI.
    let mut cli_kv_overrides = match config_overrides.parse_overrides() {
        Ok(v) => v,
        #[allow(clippy::print_stderr)]
        Err(e) => {
            eprintln!("Error parsing -c overrides: {e}");
            std::process::exit(1);
        }
    };

    let mut resolved_cwd = cwd.clone();
    let mut config_cwd = match resolved_cwd.as_deref() {
        Some(path) => {
            AbsolutePathBuf::from_absolute_path(canonicalize_existing_preserving_symlinks(path)?)?
        }
        None => AbsolutePathBuf::current_dir()?,
    };

    // we load config.toml here to determine project state.
    #[allow(clippy::print_stderr)]
    let codex_home = match find_codex_home() {
        Ok(codex_home) => codex_home,
        Err(err) => {
            eprintln!("Error finding codex home: {err}");
            std::process::exit(1);
        }
    };
    let user_config_path = config_profile_v2
        .as_ref()
        .map(|profile_v2| resolve_profile_v2_config_path(&codex_home, profile_v2));
    let loader_overrides = LoaderOverrides {
        use_memories,
        user_config_path,
        user_config_profile: config_profile_v2,
        ignore_user_config,
        ignore_user_and_project_exec_policy_rules: ignore_rules,
        ..Default::default()
    };
    if worktree
        && EnvironmentManager::prepare_from_codex_home(&codex_home)
            .await?
            .default_environment_is_remote()
    {
        anyhow::bail!("--worktree requires local execution");
    }

    let managed_worktree = if worktree {
        let embedded_network_policy =
            codex_app_server_client::EmbeddedNetworkPolicy::load(&loader_overrides).await;
        let gate_bootstrap = load_bootstrap_config_or_exit(
            &codex_home,
            /*cwd*/ None,
            cli_kv_overrides.clone(),
            loader_overrides.clone(),
            strict_config,
            CloudConfigBundleLoader::default(),
        )
        .await;
        let gate_cloud_config = managed_config_bundle_loader_for_storage(
            embedded_network_policy
                .bind_bootstrap_auth(bootstrap_auth_config(&codex_home, &gate_bootstrap)?),
            gate_bootstrap.config_layer_stack.requirements_toml(),
            /*enable_codex_api_key_env*/ false,
            /*resolution*/ None,
        )
        .await?;
        let gate_config = ConfigBuilder::default()
            .codex_home(codex_home.to_path_buf())
            .cli_overrides(cli_kv_overrides.clone())
            .loader_overrides(LoaderOverrides {
                ignore_project_config: true,
                ..loader_overrides.clone()
            })
            .fallback_cwd(Some(config_cwd.to_path_buf()))
            .strict_config(strict_config)
            .cloud_config_bundle(gate_cloud_config.clone())
            .build()
            .await?;
        if let Some(ExecCommand::Fork(args)) = command.as_mut() {
            let saved_cwd = worktree::fork_source(
                args,
                &gate_config,
                &arg0_paths,
                &cli_kv_overrides,
                &loader_overrides,
                worktree::ForkNetwork {
                    cloud_config_bundle: gate_cloud_config.clone(),
                    policy: embedded_network_policy.clone(),
                },
                strict_config,
            )
            .await?;
            if resolved_cwd.is_none() {
                config_cwd = AbsolutePathBuf::from_absolute_path(saved_cwd)?;
            }
        }
        let source_config = ConfigBuilder::default()
            .codex_home(codex_home.to_path_buf())
            .cli_overrides(cli_kv_overrides.clone())
            .loader_overrides(LoaderOverrides {
                ignore_project_config: true,
                ..loader_overrides.clone()
            })
            .fallback_cwd(Some(config_cwd.to_path_buf()))
            .strict_config(strict_config)
            .cloud_config_bundle(gate_cloud_config)
            .build()
            .await?;
        if source_config.active_project.is_untrusted() {
            anyhow::bail!("--worktree requires a source that is not explicitly untrusted");
        }
        for path in &mut add_dir {
            if path.is_relative() {
                *path = std::env::current_dir()?.join(&*path);
            }
        }
        // Allocation belongs to the host, not this session's project, profile, or overrides.
        let host_config = load_bootstrap_config_or_exit(
            &codex_home,
            /*cwd*/ None,
            Vec::new(),
            LoaderOverrides::default(),
            strict_config,
            CloudConfigBundleLoader::default(),
        )
        .await;
        let settings =
            WorktreeSettings::for_cli(&codex_home, host_config.config_toml.desktop.as_ref())?;
        let manager = WorktreeManager::new(settings);
        let checkout = manager.create(&CreateWorktree {
            source_cwd: config_cwd.as_path().to_path_buf(),
            base: None,
        })?;
        resolved_cwd = Some(checkout.cwd.clone());
        config_cwd = AbsolutePathBuf::from_absolute_path(checkout.cwd.clone())?;
        Some(ManagedExecWorktree {
            manager,
            checkout: checkout.root,
            source_cwd: checkout.source_cwd,
        })
    } else {
        None
    };
    let embedded_network_policy =
        codex_app_server_client::EmbeddedNetworkPolicy::load(&loader_overrides).await;
    let bootstrap_config = load_bootstrap_config_or_exit(
        &codex_home,
        Some(&config_cwd),
        cli_kv_overrides.clone(),
        loader_overrides.clone(),
        strict_config,
        CloudConfigBundleLoader::default(),
    )
    .await;
    let bootstrap_config_toml = &bootstrap_config.config_toml;
    let bootstrap_auth_config = embedded_network_policy
        .bind_bootstrap_auth(bootstrap_auth_config(&codex_home, &bootstrap_config)?);
    // API keys cannot fetch workspace-managed configuration. Preserve the
    // existing ChatGPT bootstrap identity even when model requests allow
    // CODEX_API_KEY.
    let cloud_config_bundle = managed_config_bundle_loader_for_storage(
        bootstrap_auth_config,
        bootstrap_config.config_layer_stack.requirements_toml(),
        /*enable_codex_api_key_env*/ false,
        /*resolution*/ None,
    )
    .await?;
    if let Some(worktree) = managed_worktree.as_ref() {
        // Destination auth can fetch source policy that the host bootstrap could not.
        let source_config = ConfigBuilder::default()
            .codex_home(codex_home.to_path_buf())
            .cli_overrides(cli_kv_overrides.clone())
            .loader_overrides(LoaderOverrides {
                ignore_project_config: true,
                ..loader_overrides.clone()
            })
            .fallback_cwd(Some(worktree.source_cwd.clone()))
            .strict_config(strict_config)
            .cloud_config_bundle(cloud_config_bundle.clone())
            .build()
            .await?;
        if source_config.active_project.is_untrusted() {
            return Err(worktree.unused_checkout_error(
                "--worktree requires a source that is not explicitly untrusted",
            ));
        }
    }
    if trust {
        // Honor the caller's project discovery settings while checking saved trust.
        let mut discovery_overrides = cli_kv_overrides.clone();
        discovery_overrides.retain(|(key, _)| key != "projects" && !key.starts_with("projects."));
        let saved_config = load_bootstrap_config_or_exit(
            &codex_home,
            Some(&config_cwd),
            discovery_overrides,
            loader_overrides.clone(),
            strict_config,
            cloud_config_bundle.clone(),
        )
        .await;
        if let Some(project) = saved_config.config_layer_stack.project_trust {
            match project.trust_level {
                Some(TrustLevel::Untrusted) => anyhow::bail!(
                    "{} is marked as untrusted. Update its trust setting first.",
                    project.trust_key
                ),
                Some(TrustLevel::Trusted) => {}
                None => {
                    let user_config = loader_overrides.user_config_path(&codex_home)?;
                    ConfigEditsBuilder::for_config_path(user_config.as_path())
                        .set_project_trust_level(project.trust_key, TrustLevel::Trusted)
                        .apply()
                        .await?;
                }
            }
        }
    }

    let model_provider = if oss {
        let bootstrap_config_with_cloud_config;
        let config_toml_for_oss = if oss_provider.is_none() {
            // The first load intentionally skips cloud config so we can read
            // auth/base-url settings needed to fetch the bundle. If OSS mode
            // needs a default provider from config, reload with the bundle.
            bootstrap_config_with_cloud_config = load_bootstrap_config_or_exit(
                &codex_home,
                Some(&config_cwd),
                cli_kv_overrides.clone(),
                loader_overrides.clone(),
                strict_config,
                cloud_config_bundle.clone(),
            )
            .await;
            &bootstrap_config_with_cloud_config.config_toml
        } else {
            bootstrap_config_toml
        };

        let resolved = resolve_oss_provider(oss_provider.as_deref(), config_toml_for_oss);

        if let Some(provider) = resolved {
            Some(provider)
        } else {
            return Err(anyhow::anyhow!(
                "No default OSS provider configured. Use --local-provider=provider or set oss_provider to one of: {LMSTUDIO_OSS_PROVIDER_ID}, {OLLAMA_OSS_PROVIDER_ID} in config.toml"
            ));
        }
    } else {
        None // No OSS mode enabled
    };

    // When using `--oss`, let the bootstrapper pick the model based on selected provider
    let model = if let Some(model) = model_cli_arg {
        Some(model)
    } else if oss {
        model_provider
            .as_ref()
            .and_then(|provider_id| get_default_model_for_oss_provider(provider_id))
            .map(std::borrow::ToOwned::to_owned)
    } else {
        None // No model specified, will use the default.
    };

    let overrides = ConfigOverrides {
        use_search_mcp: None,
        model,
        review_model: None,
        approval_policy: dangerously_bypass_approvals_and_sandbox.then_some(AskForApproval::Never),
        approvals_reviewer: None,
        reviewer_workspace_roots: None,
        sandbox_mode,
        permission_profile: None,
        default_permissions: None,
        persisted_permission_profile_id: None,
        persisted_permission_profile: None,
        cwd: resolved_cwd,
        workspace_roots: None,
        model_provider: model_provider.clone(),
        service_tier: None,
        codex_self_exe: arg0_paths.codex_self_exe.clone(),
        codex_linux_sandbox_exe: arg0_paths.codex_linux_sandbox_exe.clone(),
        main_execve_wrapper_exe: None,
        base_instructions: None,
        developer_instructions: None,
        personality: None,
        compact_prompt: None,
        show_raw_agent_reasoning: oss.then_some(true),
        tools_web_search_request: None,
        ephemeral: ephemeral.then_some(true),
        bypass_hook_trust: bypass_hook_trust.then_some(true),
        additional_writable_roots: add_dir,
    };

    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.to_path_buf())
        .cli_overrides(cli_kv_overrides.clone())
        .harness_overrides(overrides.clone())
        .loader_overrides(loader_overrides.clone())
        .strict_config(strict_config)
        .cloud_config_bundle(cloud_config_bundle.clone())
        .build()
        .await?;
    embedded_network_policy.activate(&mut config);
    #[allow(clippy::print_stderr)]
    if config
        .config_layer_stack
        .all_layers_low_to_high()
        .any(|layer| {
            matches!(layer.name, codex_config::ConfigLayerSource::Project { .. })
                && layer.disabled_reason.is_some()
        })
    {
        eprintln!(
            "warning: Untrusted project-local configuration is disabled. Run `codex exec --trust` to allow project configuration and MCP servers for this and future chats in the project, including MCP commands outside the sandbox. Explicitly untrusted projects must have their trust setting updated first."
        );
    }
    let daybreak_override = cli_kv_overrides
        .iter()
        .any(|(key, _)| key == "daybreak")
        .then_some(config.daybreak_enabled);

    #[allow(clippy::print_stderr)]
    match check_execpolicy_for_warnings(&config.config_layer_stack).await {
        Ok(None) => {}
        Ok(Some(err)) | Err(err) => {
            eprintln!(
                "Error loading rules:\n{}",
                format_exec_policy_error_with_source(&err)
            );
            std::process::exit(1);
        }
    }

    set_default_client_residency_requirement(config.enforce_residency.value());

    // Cloud checks the saved ChatGPT login at connection time. The local check
    // prefers CODEX_API_KEY and can clear the saved login on a mismatch.
    if !cloud.enabled
        && !is_workload_identity_selected()
        && let Err(err) = enforce_login_restrictions(&config.auth_config()).await
    {
        eprintln!("{err}");
        std::process::exit(1);
    }

    if cloud.enabled {
        codex_app_server_client::cloud_backend::validate_cli_config(&config)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        anyhow::ensure!(
            skip_git_repo_check || get_git_repo_root(config.cwd.as_path()).is_some(),
            "Not inside a trusted directory and --skip-git-repo-check was not specified."
        );
        let turn = remote::prepare(command, prompt, images, color, last_message_file, json_mode)?;
        let model = if overrides.model.is_some()
            || cli_kv_overrides.iter().any(|(key, _)| key == "model")
        {
            config.model.clone()
        } else {
            None
        };
        return remote::run_cloud(
            turn,
            &config,
            model,
            conversation.effort,
            cloud.environment,
            loader_overrides,
            strict_config,
        )
        .await;
    }

    let otel = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        codex_core::otel_init::build_provider(
            &config,
            env!("CARGO_PKG_VERSION"),
            /*service_name_override*/ None,
            DEFAULT_ANALYTICS_ENABLED,
        )
    })) {
        Ok(Ok(otel)) => otel,
        Ok(Err(e)) => {
            eprintln!("Could not create otel exporter: {e}");
            None
        }
        Err(_) => {
            eprintln!("Could not create otel exporter: panicked during initialization");
            None
        }
    };
    if let Some(metrics) = otel.as_ref().and_then(codex_otel::OtelProvider::metrics) {
        let command_name = match &command {
            None => "exec",
            Some(ExecCommand::Resume(_)) => "exec_resume",
            Some(ExecCommand::Fork(_)) => "exec_fork",
            Some(ExecCommand::Review(_)) => "review",
        };
        override_usage.record(
            config.analytics_enabled,
            command_name,
            "none",
            |name, tags| {
                let _ = metrics.counter(name, /*inc*/ 1, tags);
            },
        );
    }
    codex_core::otel_init::record_process_start(otel.as_ref(), "codex_exec");
    codex_core::otel_init::install_sqlite_telemetry(otel.as_ref(), "codex_exec");

    let otel_logger_layer = otel.as_ref().and_then(|o| o.logger_layer());

    let otel_tracing_layer = otel.as_ref().and_then(|o| o.tracing_layer());

    let _ = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(otel_tracing_layer)
        .with(otel_logger_layer)
        .try_init();

    let exec_span = exec_root_span();
    if let Some(context) = traceparent_context_from_env() {
        set_parent_from_context(&exec_span, context);
    }
    let config_warnings: Vec<ConfigWarningNotification> = config
        .startup_warnings
        .iter()
        .map(|warning| ConfigWarningNotification {
            summary: warning.clone(),
            details: None,
            path: None,
            range: None,
        })
        .collect();
    let local_runtime_paths = ExecServerRuntimeOptions::from_optional_paths(
        arg0_paths.codex_self_exe.clone(),
        arg0_paths.codex_linux_sandbox_exe.clone(),
    )?;
    #[cfg(target_os = "macos")]
    let local_runtime_paths = local_runtime_paths.with_allowed_symlinked_codex_home(
        codex_config::allowed_symlinked_codex_home(&config.config_layer_stack, &config.codex_home),
    );
    let state_db = codex_core::init_state_db(&config).await;
    let environment_manager = if loader_overrides.ignore_user_config {
        EnvironmentManager::from_env(
            Some(local_runtime_paths),
            embedded_network_policy.bind(config.http_client_factory()),
        )
        .await?
    } else {
        EnvironmentManager::from_codex_home(
            config.codex_home.clone(),
            Some(local_runtime_paths),
            embedded_network_policy.bind(config.http_client_factory()),
        )
        .await?
    };
    if let Some(provider) = &model_provider {
        // Keep app-server config reloads aligned with the explicit --oss selection.
        cli_kv_overrides.push(("model_provider".to_string(), provider.clone().into()));
    }

    let in_process_start_args = InProcessClientStartArgs {
        required_human_approval: false,
        arg0_paths,
        config: std::sync::Arc::new(config.clone()),
        cli_overrides: cli_kv_overrides,
        // An explicit thread/start cwd can grant trust when the sandbox is writable.
        // Give the embedded server its working directory as a default instead.
        loader_overrides: LoaderOverrides {
            default_cwd: Some(config.cwd.clone()),
            ..loader_overrides
        },
        strict_config,
        cloud_config_bundle,
        embedded_network_policy,
        feedback: CodexFeedback::new(),
        log_db: None,
        state_db: state_db.clone(),
        environment_manager: std::sync::Arc::new(environment_manager),
        config_warnings,
        session_source: SessionSource::Exec,
        enable_codex_api_key_env: true,
        client_name: "codex_exec".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    };
    run_exec_session(ExecRunArgs {
        override_saved_summary: conversation.reasoning_summary.is_some(),
        in_process_start_args,
        state_db,
        command,
        config,
        overrides,
        daybreak_override,
        dangerously_bypass_approvals_and_sandbox,
        exec_span: exec_span.clone(),
        images,
        json_mode,
        last_message_file,
        model_provider,
        managed_worktree,
        oss,
        output_schema_path,
        prompt,
        skip_git_repo_check,
        stderr_with_ansi,
        thread_source: thread_source.map(Into::into).unwrap_or(ThreadSource::User),
        cyber_access_program: cyber_access_program.map(Into::into),
    })
    .instrument(exec_span)
    .await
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
        ConfigLoadOptions {
            loader_overrides,
            strict_config,
            cloud_config_bundle,
        },
    )
    .await
    {
        Ok(config_toml) => config_toml,
        Err(err) => {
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

async fn run_exec_session(args: ExecRunArgs) -> anyhow::Result<()> {
    let ExecRunArgs {
        override_saved_summary,
        in_process_start_args,
        state_db,
        command,
        config,
        mut overrides,
        daybreak_override,
        dangerously_bypass_approvals_and_sandbox,
        exec_span,
        images,
        json_mode,
        last_message_file,
        model_provider,
        managed_worktree,
        oss,
        output_schema_path,
        prompt,
        skip_git_repo_check,
        stderr_with_ansi,
        thread_source,
        cyber_access_program,
    } = args;

    if config.features.enabled(Feature::CliDaybreak)
        && config.daybreak_enabled
        && !matches!(&command, Some(ExecCommand::Review(_)))
    {
        anyhow::ensure!(
            !oss || matches!(
                &command,
                Some(ExecCommand::Resume(_) | ExecCommand::Fork(_))
            ),
            "Daybreak requires the OpenAI model provider"
        );
    }

    let mut event_processor: Box<dyn EventProcessor> = match json_mode {
        true => Box::new(EventProcessorWithJsonOutput::new(last_message_file.clone())),
        false => Box::new(EventProcessorWithHumanOutput::create_with_ansi(
            stderr_with_ansi,
            Some(&config),
            last_message_file.clone(),
        )),
    };
    #[cfg(unix)]
    let interrupt_output = event_processor.output().enable_interrupts()?;
    if oss {
        // We're in the oss section, so provider_id should be Some
        // Let's handle None case gracefully though just in case
        let provider_id = match model_provider.as_ref() {
            Some(id) => id,
            None => {
                error!("OSS provider unexpectedly not set when oss flag is used");
                return Err(anyhow::anyhow!(
                    "OSS provider not set but oss flag was used"
                ));
            }
        };
        ensure_oss_provider_ready(
            provider_id,
            config.model_providers.get(provider_id),
            config.model.as_deref(),
            config.http_client_factory(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("OSS setup failed: {e}"))?;
    }

    let default_cwd = config.cwd.to_path_buf();
    // Match the TUI. Only explicit launch choices should displace saved settings.
    if overrides.model.is_none() {
        overrides.model = launch_value(&config, "model")
            .and_then(|model| model.as_str())
            .map(str::to_owned);
    }
    if overrides.model_provider.is_some() || launch_value(&config, "model_provider").is_some() {
        overrides.model_provider = Some(config.model_provider_id.clone());
    }

    let (initial_operation, prompt_summary) = match (command.as_ref(), prompt, images) {
        (Some(ExecCommand::Review(review_cli)), _, _) => {
            let review_request = build_review_request(review_cli)?;
            let summary = codex_core::review_prompts::user_facing_hint(&review_request.target);
            (InitialOperation::Review { review_request }, summary)
        }
        (Some(ExecCommand::Resume(args)), root_prompt, imgs) => {
            let prompt_arg = args
                .prompt
                .clone()
                .or_else(|| {
                    if args.last {
                        args.session_id.clone()
                    } else {
                        None
                    }
                })
                .or(root_prompt);
            let prompt_text = resolve_prompt_with_stdin_context(prompt_arg);
            let mut items: Vec<UserInput> = imgs
                .into_iter()
                .chain(args.images.iter().cloned())
                .map(|path| UserInput::LocalImage { path, detail: None })
                .collect();
            items.push(UserInput::Text {
                text: prompt_text.clone(),
                // CLI input doesn't track UI element ranges, so none are available here.
                text_elements: Vec::new(),
            });
            let output_schema = load_output_schema(output_schema_path.clone());
            (
                InitialOperation::UserTurn {
                    items,
                    output_schema,
                },
                prompt_text,
            )
        }
        (Some(ExecCommand::Fork(args)), root_prompt, imgs) => {
            let prompt_arg = args.prompt.clone().or(root_prompt);
            if let Some(prompt_arg) = prompt_arg {
                let prompt_text = resolve_prompt_with_stdin_context(Some(prompt_arg));
                let mut items: Vec<UserInput> = imgs
                    .into_iter()
                    .chain(args.images.iter().cloned())
                    .map(|path| UserInput::LocalImage { path, detail: None })
                    .collect();
                items.push(UserInput::Text {
                    text: prompt_text.clone(),
                    text_elements: Vec::new(),
                });
                let output_schema = load_output_schema(output_schema_path);
                (
                    InitialOperation::UserTurn {
                        items,
                        output_schema,
                    },
                    prompt_text,
                )
            } else if !imgs.is_empty() || !args.images.is_empty() {
                anyhow::bail!("Forking with images requires a prompt");
            } else if output_schema_path.is_some() || last_message_file.is_some() {
                anyhow::bail!("Forking with output options requires a prompt");
            } else if config.ephemeral {
                anyhow::bail!("Ephemeral forks require a prompt");
            } else {
                (InitialOperation::ForkOnly, String::new())
            }
        }
        (None, root_prompt, imgs) => {
            let prompt_text = resolve_prompt_with_stdin_context(root_prompt);
            let mut items: Vec<UserInput> = imgs
                .into_iter()
                .map(|path| UserInput::LocalImage { path, detail: None })
                .collect();
            items.push(UserInput::Text {
                text: prompt_text.clone(),
                // CLI input doesn't track UI element ranges, so none are available here.
                text_elements: Vec::new(),
            });
            let output_schema = load_output_schema(output_schema_path);
            (
                InitialOperation::UserTurn {
                    items,
                    output_schema,
                },
                prompt_text,
            )
        }
    };

    // When --yolo (dangerously_bypass_approvals_and_sandbox) is set, also skip the git repo check
    // since the user is explicitly running in an externally sandboxed environment.
    if !skip_git_repo_check
        && !dangerously_bypass_approvals_and_sandbox
        && get_git_repo_root(&default_cwd).is_none()
    {
        eprintln!("Not inside a trusted directory and --skip-git-repo-check was not specified.");
        std::process::exit(1);
    }

    // Bind before starting the agent. Sandbox activity cannot redirect the final write.
    let bound_output = last_message_file
        .as_deref()
        .map(|path| {
            codex_exec_server::BoundOutput::open(path).map_err(|error| {
                anyhow::anyhow!("Failed to open last message file {path:?}: {error}")
            })
        })
        .transpose()?;

    let mut request_ids = RequestIdSequencer::new();
    let client = AppServerClient::InProcess(
        InProcessAppServerClient::start(in_process_start_args)
            .await
            .map_err(|err| {
                anyhow::anyhow!("failed to initialize in-process app-server client: {err}")
            })?,
    );

    // An overridden endpoint may supply credentials upstream. Only reject a
    // confirmed missing login for the built-in provider's default endpoint.
    if !matches!(initial_operation, InitialOperation::ForkOnly)
        && config.model_provider_id == OPENAI_PROVIDER_ID
        && config.model_provider.base_url.is_none()
        && !is_workload_identity_selected()
        && let Ok(status) = client
            .request_typed::<GetAuthStatusResponse>(ClientRequest::GetAuthStatus {
                request_id: request_ids.next(),
                params: GetAuthStatusParams {
                    include_token: Some(false),
                    refresh_token: Some(false),
                },
            })
            .await
        && status.requires_openai_auth == Some(true)
        && status.auth_method.is_none()
    {
        let message = "Not logged in. Run `codex login` or set CODEX_API_KEY.";
        if let Some(worktree) = &managed_worktree
            && let Err(err) = worktree
                .manager
                .remove(&worktree.source_cwd, &worktree.checkout)
        {
            anyhow::bail!(
                "{message} Could not remove unused checkout at {}: {err}. Remove it manually with `git worktree remove` when safe.",
                worktree.checkout.display()
            );
        }
        anyhow::bail!(message);
    }

    let mut daybreak_enabled = config.daybreak_enabled;
    let mut resumed_in_plan_mode = false;
    let mut first_turn_cwd = Some(default_cwd);
    let mut first_turn_workspace_roots = None;
    let start_params = || ThreadStartParams {
        model: overrides.model.clone(),
        model_provider: overrides.model_provider.clone(),
        experimental_raw_events: json_mode,
        ..thread_start_params_from_config(&config, &thread_source)
    };
    // Config can change while exec waits for stdin. Use the loaded thread's permissions.
    let AppServerClient::InProcess(embedded_client) = &client else {
        unreachable!("local exec uses an embedded app-server");
    };
    let read_permissions = async |thread: &AppServerThread| -> anyhow::Result<_> {
        let id = ThreadId::from_string(&thread.id)?;
        Ok(embedded_client.thread_permissions(id).await?)
    };
    let permissions;
    let (history_mode, fallback_session_configured) = if let Some(ExecCommand::Resume(args)) =
        command.as_ref()
    {
        if let Some(thread_id) =
            resolve_resume_thread_id(&client, &config, state_db.as_ref(), args).await?
        {
            let mut params = thread_resume_params_from_config(&config, thread_id, &overrides)?;
            // Saved summaries take precedence unless the resume request explicitly selects one.
            if override_saved_summary && let Some(summary) = config.model_reasoning_summary {
                params
                    .config
                    .get_or_insert_default()
                    .insert("model_reasoning_summary".into(), summary.to_string().into());
            }
            let response: ThreadResumeResponse = send_request_with_response(
                &client,
                ClientRequest::ThreadResume {
                    request_id: request_ids.next(),
                    params,
                },
                "thread/resume",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            permissions = read_permissions(&response.thread).await?;
            let session_configured =
                session_configured_from_thread_resume_response(&response, permissions.profile)
                    .map_err(anyhow::Error::msg)?;
            // Plan mode rejects automatic turns even when the saved goal is active.
            resumed_in_plan_mode = response
                .collaboration_mode
                .is_some_and(|mode| mode.mode == codex_protocol::config_types::ModeKind::Plan);
            // Resume already chose the cwd and environments, including any explicit -C.
            first_turn_cwd = None;
            if !overrides.additional_writable_roots.is_empty() {
                let mut roots = response
                    .runtime_workspace_roots
                    .into_iter()
                    .map(AbsolutePathBuf::try_from)
                    .collect::<Result<Vec<_>, _>>()?;
                roots.extend(overrides.additional_writable_roots.into_iter().map(|path| {
                    AbsolutePathBuf::resolve_path_against_base(path, config.cwd.as_path())
                }));
                first_turn_workspace_roots = Some(roots);
            }
            daybreak_enabled = daybreak_override
                .or(response.thread.daybreak_enabled)
                .unwrap_or(false);
            (response.thread.history_mode, session_configured)
        } else {
            let response = start_thread(&client, &mut request_ids, start_params())
                .await
                .map_err(anyhow::Error::msg)?;
            permissions = read_permissions(&response.thread).await?;
            let event =
                session_configured_from_thread_start_response(&response, permissions.profile)
                    .map_err(anyhow::Error::msg)?;
            (response.thread.history_mode, event)
        }
    } else if let Some(ExecCommand::Fork(args)) = command.as_ref() {
        let source_args = crate::cli::ResumeArgs {
            prompt_options: Default::default(),
            session_id: Some(args.session_id.clone()),
            last: false,
            all: true,
            images: Vec::new(),
            prompt: None,
        };
        let source_thread_id =
            resolve_resume_thread_id(&client, &config, state_db.as_ref(), &source_args)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Session not found: {}", args.session_id))?;
        let source_daybreak = if config.ephemeral && daybreak_override.is_none() {
            let response: ThreadReadResponse = send_request_with_response(
                &client,
                ClientRequest::ThreadRead {
                    request_id: request_ids.next(),
                    params: ThreadReadParams {
                        thread_id: source_thread_id.clone(),
                        include_turns: false,
                    },
                },
                "thread/read",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            response.thread.daybreak_enabled
        } else {
            None
        };
        let settings = inherited_thread_permissions(&config, &overrides)?;
        let response: ThreadForkResponse = send_request_with_response(
            &client,
            ClientRequest::ThreadFork {
                request_id: request_ids.next(),
                params: ThreadForkParams {
                    thread_id: source_thread_id,
                    model: overrides.model.clone(),
                    model_provider: overrides.model_provider.clone(),
                    cwd: Some(config.cwd.to_string_lossy().to_string()),
                    runtime_workspace_roots: Some(LegacyAppPathString::from_abs_paths(
                        &config.workspace_roots,
                    )),
                    approval_policy: settings.approval_policy,
                    approvals_reviewer: settings.approvals_reviewer,
                    sandbox: settings.sandbox,
                    permissions: settings.permissions,
                    config: thread_config_overrides_from_config(&config),
                    ephemeral: config.ephemeral,
                    thread_source: Some(thread_source.clone()),
                    exclude_turns: true,
                    defer_goal_continuation: !config.ephemeral,
                    ..ThreadForkParams::default()
                },
            },
            "thread/fork",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        permissions = read_permissions(&response.thread).await?;
        let session_configured = session_configured_from_thread_response(
            &response.thread.session_id,
            &response.thread.id,
            response.thread.forked_from_id.as_deref(),
            response.thread.parent_thread_id.as_deref(),
            response.thread.thread_source.clone().map(Into::into),
            response.thread.name.clone(),
            response.thread.path.clone(),
            response.model,
            response.model_provider,
            response.service_tier,
            response.approval_policy.to_core(),
            response.approvals_reviewer.to_core(),
            permissions.profile,
            response.active_permission_profile.map(Into::into),
            response.cwd,
            response.reasoning_effort,
        )
        .map_err(anyhow::Error::msg)?;
        daybreak_enabled = daybreak_override
            .or(response.thread.daybreak_enabled)
            .or(source_daybreak)
            .unwrap_or(false);
        (response.thread.history_mode, session_configured)
    } else {
        let response = start_thread(&client, &mut request_ids, start_params())
            .await
            .map_err(|err| match &managed_worktree {
                Some(worktree) => worktree.unused_checkout_error(&err),
                None => anyhow::Error::msg(err),
            })?;
        permissions = read_permissions(&response.thread).await?;
        let event = session_configured_from_thread_start_response(&response, permissions.profile)
            .map_err(anyhow::Error::msg)?;
        (response.thread.history_mode, event)
    };

    let primary_thread_id = fallback_session_configured.thread_id;
    if let Some(worktree) = managed_worktree.as_ref() {
        worktree
            .manager
            .bind_thread(&worktree.checkout, &primary_thread_id.to_string())?;
    }

    let primary_thread_id_for_span = primary_thread_id.to_string();
    // Use the start/resume response as the authoritative bootstrap payload.
    // Waiting for a later streamed `SessionConfigured` event adds up to 10s of
    // avoidable startup latency on the in-process path.
    let mut session_configured = fallback_session_configured;
    if matches!(initial_operation, InitialOperation::UserTurn { .. }) {
        approval_warning::warn_if_human_approval(
            session_configured.approval_policy.into(),
            session_configured.approvals_reviewer.into(),
            /*flags_supported*/ true,
        );
    }

    exec_span.record("thread.id", primary_thread_id_for_span.as_str());

    // Print the effective configuration and initial request so users can see what Codex
    // is using.
    // With --add-dir, report the host's effective grant after turn/start applies the additions.
    let summary_after_turn_start = !json_mode && first_turn_workspace_roots.is_some();
    if !summary_after_turn_start {
        event_processor.print_config_summary(
            &config,
            &prompt_summary,
            &session_configured,
            &permissions.workspace_roots,
        );
    }
    if !json_mode
        && let Some(message) = codex_core::config::system_bwrap_warning(
            &session_configured.permission_profile,
            &session_configured.cwd,
        )
    {
        event_processor.process_warning(message);
    }

    info!("Codex initialized with event: {session_configured:?}");

    let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel::<()>();
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! {
            Ok(()) = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        let _ = interrupt_tx.send(());
        #[cfg(unix)]
        let _ = interrupt_output.send(event_processor::WriteStatus::Interrupted);
    });

    let mut follow_goals = false;
    let (task_id, pending_review) = match initial_operation {
        InitialOperation::ForkOnly => {
            request_shutdown(&client, &mut request_ids, &primary_thread_id_for_span)
                .await
                .map_err(anyhow::Error::msg)?;
            client
                .shutdown()
                .await
                .map_err(|err| anyhow::anyhow!("in-process app-server shutdown failed: {err}"))?;
            event_processor.print_final_output(bound_output)?;
            if event_processor.output().truncated() {
                std::process::exit(1);
            }
            return Ok(());
        }
        InitialOperation::UserTurn {
            items,
            output_schema,
        } => {
            // Automatic turns don't inherit the requested output schema.
            follow_goals = !resumed_in_plan_mode && output_schema.is_none();
            let cyber_access_program = match cyber_access_program {
                Some(program) => Some(program),
                None if config.features.enabled(Feature::CliDaybreak) => {
                    daybreak::program_for_turn(
                        &config,
                        &client,
                        &mut request_ids,
                        &session_configured,
                        daybreak_enabled,
                    )
                    .await?
                }
                None => None,
            };
            let response: TurnStartResponse = send_request_with_response(
                &client,
                ClientRequest::TurnStart {
                    request_id: request_ids.next(),
                    params: TurnStartParams {
                        disabled_plugin_ids: None,
                        thread_id: primary_thread_id_for_span.clone(),
                        turn_trigger: Some("exec".to_string()),
                        parent_turn_id: None,
                        root_turn_id: None,
                        client_user_message_id: None,
                        input: items.into_iter().map(Into::into).collect(),
                        tool_output: None,
                        responsesapi_client_metadata: None,
                        responsesapi_client_metadata_patch: None,
                        additional_context: None,
                        environments: None,
                        cwd: first_turn_cwd,
                        runtime_workspace_roots: first_turn_workspace_roots,
                        approval_policy: None,
                        approvals_reviewer: None,
                        sandbox_policy: None,
                        permissions: None,
                        model: None,
                        service_tier: None,
                        service_tier_for_turn: None,
                        effort: None,
                        summary: None,
                        personality: None,
                        output_schema,
                        collaboration_mode: None,
                        multi_agent_mode: None,
                        cyber_access_program,
                    },
                },
                "turn/start",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            if summary_after_turn_start {
                let permissions = embedded_client
                    .thread_permissions(primary_thread_id)
                    .await?;
                session_configured.permission_profile = permissions.profile;
                event_processor.print_config_summary(
                    &config,
                    &prompt_summary,
                    &session_configured,
                    &permissions.workspace_roots,
                );
            }
            let task_id = response.turn.id;
            info!("Sent prompt with event ID: {task_id}");
            (task_id, None)
        }
        InitialOperation::Review { review_request } => {
            let response: ReviewStartResponse = send_request_with_response(
                &client,
                ClientRequest::ReviewStart {
                    request_id: request_ids.next(),
                    params: ReviewStartParams {
                        thread_id: primary_thread_id_for_span.clone(),
                        target: review_target_to_api(review_request.target),
                        delivery: None,
                    },
                },
                "review/start",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let _ = event_processor.process_server_notification(ServerNotification::TurnStarted(
                TurnStartedNotification {
                    thread_id: response.review_thread_id.clone(),
                    turn: response.turn.clone(),
                },
            ));
            let task_id = response.turn.id.clone();
            info!("Sent review request with event ID: {task_id}");
            (task_id, Some(response.turn))
        }
    };
    exec_span.record("turn.id", task_id.as_str());

    finish_turn(
        client,
        request_ids,
        ExecTurn {
            thread_id: primary_thread_id.to_string(),
            turn_id: task_id,
            follow_goals,
            pending_review,
            ephemeral: config.ephemeral,
            history_mode,
        },
        event_processor,
        bound_output,
        interrupt_rx,
    )
    .await
}

struct ExecTurn {
    thread_id: String,
    turn_id: String,
    follow_goals: bool,
    pending_review: Option<Turn>,
    ephemeral: bool,
    history_mode: ThreadHistoryMode,
}

// Goal notifications can overtake earlier turn boundaries in the app-server listener.
#[derive(Default)]
struct GoalUpdates {
    active: bool,
    last_completed: Option<String>,
    pending: HashMap<String, bool>,
}

impl GoalUpdates {
    fn update(&mut self, turn_id: Option<&str>, status: ThreadGoalStatus) {
        let active = status == ThreadGoalStatus::Active;
        match turn_id {
            Some(id) if Some(id) == self.last_completed.as_deref() => self.active = active,
            Some(id) => {
                self.pending.insert(id.to_owned(), active);
            }
            None => {
                self.active = active;
                self.pending.clear();
            }
        }
    }

    fn complete_turn(&mut self, turn_id: &str) {
        self.last_completed = Some(turn_id.to_owned());
        if let Some(active) = self.pending.remove(turn_id) {
            self.active = active;
        }
    }
}

async fn finish_turn(
    mut client: AppServerClient,
    mut request_ids: RequestIdSequencer,
    turn: ExecTurn,
    mut event_processor: Box<dyn EventProcessor>,
    bound_output: Option<codex_exec_server::BoundOutput>,
    mut interrupt_rx: mpsc::UnboundedReceiver<()>,
) -> anyhow::Result<()> {
    let ExecTurn {
        thread_id,
        turn_id: mut task_id,
        follow_goals,
        mut pending_review,
        ephemeral: thread_ephemeral,
        history_mode,
    } = turn;
    let root_turn_id = task_id.clone();
    let mut goal = GoalUpdates::default();
    // The server can decline an automatic turn without changing the active goal.
    let mut goal_turn_deadline = None;
    // Track whether a fatal error was reported by the server so we can
    // exit with a non-zero status for automation-friendly signaling.
    let mut error_seen = false;
    let mut cloud_turn_started = matches!(client, AppServerClient::Cloud(_)).then_some(false);
    let mut interrupt_channel_open = true;
    let primary_thread_id_for_requests = thread_id;
    loop {
        let server_event = tokio::select! {
            maybe_interrupt = interrupt_rx.recv(), if interrupt_channel_open => {
                if maybe_interrupt.is_none() {
                    interrupt_channel_open = false;
                    continue;
                }
                // A turn can complete before the interrupt reaches the server.
                error_seen |= follow_goals;
                if let Err(err) = send_request_with_response::<TurnInterruptResponse>(
                    &client,
                    ClientRequest::TurnInterrupt {
                        request_id: request_ids.next(),
                        params: TurnInterruptParams {
                            thread_id: primary_thread_id_for_requests.clone(),
                            // Local exec owns the thread. An untargeted interrupt also
                            // works before the server announces the turn as active.
                            turn_id: match &client {
                                AppServerClient::InProcess(_) => String::new(),
                                AppServerClient::Cloud(_) | AppServerClient::Remote(_) => task_id.clone(),
                            },
                        },
                    },
                    "turn/interrupt",
                )
                .await
                {
                    warn!("turn/interrupt failed: {err}");
                }
                if goal_turn_deadline.is_some() {
                    break;
                }
                continue;
            }
            _ = tokio::time::sleep_until(goal_turn_deadline.unwrap_or_else(Instant::now)), if goal_turn_deadline.is_some() => {
                event_processor.process_warning("Timed out waiting for the next goal turn to start.".to_string());
                error_seen = true;
                break;
            }
            maybe_event = client.next_event() => maybe_event,
        };

        let Some(server_event) = server_event else {
            anyhow::bail!("app-server disconnected before turn completion");
        };

        match server_event {
            AppServerEvent::ServerRequest(request) => {
                handle_server_request(&client, *request, &mut error_seen).await;
            }
            AppServerEvent::ServerNotification(notification) => {
                let mut notification = *notification;
                match &notification {
                    ServerNotification::ThreadGoalUpdated(update)
                        if follow_goals && update.thread_id == primary_thread_id_for_requests =>
                    {
                        goal.update(update.turn_id.as_deref(), update.goal.status);
                    }
                    ServerNotification::ThreadGoalCleared(clear)
                        if clear.thread_id == primary_thread_id_for_requests =>
                    {
                        goal = GoalUpdates::default();
                    }
                    ServerNotification::TurnCompleted(done)
                        if follow_goals && done.thread_id == primary_thread_id_for_requests =>
                    {
                        goal.complete_turn(&done.turn.id);
                    }
                    ServerNotification::TurnStarted(start)
                        if goal_turn_deadline.is_some()
                            && start.thread_id == primary_thread_id_for_requests
                            && start.turn.id != task_id =>
                    {
                        // A queued prompt can win the idle slot. Only follow work
                        // rooted in the prompt submitted by this invocation.
                        if start.turn.root_turn_id.as_deref() != Some(root_turn_id.as_str()) {
                            break;
                        }
                        task_id.clone_from(&start.turn.id);
                        goal_turn_deadline = None;
                    }
                    _ => {}
                }
                if goal_turn_deadline.is_some() {
                    if !goal.active {
                        break;
                    }
                    continue;
                }
                if let ServerNotification::Error(payload) = &notification {
                    if payload.thread_id == primary_thread_id_for_requests
                        && payload.turn_id == task_id
                        && !payload.will_retry
                    {
                        error_seen = true;
                    }
                } else if let ServerNotification::TurnCompleted(payload) = &notification
                    && payload.thread_id == primary_thread_id_for_requests
                    && payload.turn.id == task_id
                    && matches!(
                        payload.turn.status,
                        codex_app_server_protocol::TurnStatus::Failed
                            | codex_app_server_protocol::TurnStatus::Interrupted
                    )
                {
                    error_seen = true;
                }

                if should_process_notification(
                    &notification,
                    &primary_thread_id_for_requests,
                    &task_id,
                    cloud_turn_started.as_mut(),
                ) {
                    if let Err(err) = maybe_backfill_turn_completed_items(
                        thread_ephemeral,
                        history_mode,
                        &client,
                        &mut request_ids,
                        &mut notification,
                    )
                    .await
                    {
                        if matches!(client, AppServerClient::Cloud(_))
                            && matches!(&notification, ServerNotification::TurnCompleted(turn) if turn.turn.status == codex_app_server_protocol::TurnStatus::Completed)
                        {
                            anyhow::bail!("Could not recover the Cloud reply: {err}");
                        }
                        warn!("{err}");
                    }

                    // Exec announces the review before Git resolves its target. If setup
                    // fails, no task exists to send the matching completion.
                    if let ServerNotification::ItemCompleted(item) = &notification
                        && matches!(
                            item.item.payload,
                            ThreadItemPayload::EnteredReviewMode { .. }
                        )
                    {
                        pending_review = None;
                    } else if let ServerNotification::Error(error) = &notification
                        && !error.will_retry
                        && let Some(mut turn) = pending_review.take()
                    {
                        let _ = event_processor.process_server_notification(notification);
                        turn.status = codex_app_server_protocol::TurnStatus::Failed;
                        notification =
                            ServerNotification::TurnCompleted(TurnCompletedNotification {
                                thread_id: primary_thread_id_for_requests.clone(),
                                turn,
                            });
                    }

                    match event_processor.process_server_notification(notification) {
                        CodexStatus::Running => {}
                        CodexStatus::InitiateShutdown if goal.active && !error_seen => {
                            goal_turn_deadline = Some(Instant::now() + Duration::from_secs(30));
                        }
                        CodexStatus::InitiateShutdown => {
                            if let Err(err) = request_shutdown(
                                &client,
                                &mut request_ids,
                                &primary_thread_id_for_requests,
                            )
                            .await
                            {
                                warn!("thread/unsubscribe failed during shutdown: {err}");
                            }
                            break;
                        }
                    }
                }
            }
            AppServerEvent::Disconnected { message } => {
                anyhow::bail!("app-server disconnected: {message}")
            }
            AppServerEvent::ThreadStreamDisconnected(error) => {
                anyhow::bail!("app-server stream disconnected: {}", error.error.message)
            }
            AppServerEvent::CloudInventoryChanged(Some(notification)) => {
                if let ServerNotification::ThreadStatusChanged(status) = *notification
                    && status.thread_id == primary_thread_id_for_requests
                    && matches!(status.status, codex_app_server_protocol::ThreadStatus::Active { active_flags } if !active_flags.is_empty())
                {
                    anyhow::bail!(
                        "Cloud thread {primary_thread_id_for_requests} is waiting for approval or user input. Open it in an interactive client to continue."
                    );
                }
            }
            AppServerEvent::CloudInventoryChanged(None)
            | AppServerEvent::ThreadStreamReconnected(_) => {}
            AppServerEvent::Lagged { skipped } => {
                let message = lagged_event_warning_message(skipped);
                warn!("{message}");
                event_processor.process_warning(message);
            }
        }
    }

    if let Err(err) = client.shutdown().await {
        warn!("in-process app-server shutdown failed: {err}");
    }
    // An interrupt may have cut off a completed turn's last event. Do not
    // report success or overwrite the last-message file in that case.
    if !(event_processor.output().truncated() || goal.active && error_seen) {
        event_processor.print_final_output(bound_output)?;
    }
    if error_seen || event_processor.output().truncated() {
        std::process::exit(1);
    }

    Ok(())
}

async fn start_thread(
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
    mut params: ThreadStartParams,
) -> Result<ThreadStartResponse, String> {
    loop {
        match client
            .request_typed(ClientRequest::ThreadStart {
                request_id: request_ids.next(),
                params: params.clone(),
            })
            .await
        {
            Ok(response) => return Ok(response),
            Err(TypedRequestError::Server { source, .. })
                if params.history_mode.is_some()
                    && source.code == -32600
                    && source.message
                        == "paginated threads require thread/turns/list and thread/items/list support" =>
            {
                params.history_mode = None;
            }
            Err(err) => return Err(format!("thread/start: {err}")),
        }
    }
}

fn thread_start_params_from_config(
    config: &Config,
    thread_source: &ThreadSource,
) -> ThreadStartParams {
    let permissions = permissions_selection_from_config(config);
    let sandbox = permissions.is_none().then(|| {
        sandbox_mode_from_permission_profile(
            &config.permissions.effective_permission_profile(),
            config.cwd.as_path(),
        )
    });
    ThreadStartParams {
        runtime_workspace_roots: Some(LegacyAppPathString::from_abs_paths(&config.workspace_roots)),
        approval_policy: Some(config.permissions.approval_policy.value().into()),
        approvals_reviewer: Some(config.approvals_reviewer.into()),
        sandbox: sandbox.flatten(),
        permissions,
        config: thread_config_overrides_from_config(config),
        ephemeral: Some(config.ephemeral),
        daybreak_enabled: (config.daybreak_enabled && !config.ephemeral).then_some(true),
        history_mode: (!config.ephemeral).then_some(ThreadHistoryMode::Paginated),
        thread_source: Some(thread_source.clone()),
        ..ThreadStartParams::default()
    }
}

fn is_launch_source(source: &ConfigLayerSource) -> bool {
    matches!(
        source,
        ConfigLayerSource::SessionFlags
            | ConfigLayerSource::User {
                profile: Some(_),
                ..
            }
    )
}

fn launch_value<'a>(config: &'a Config, key: &str) -> Option<&'a codex_config::TomlValue> {
    let layer = config
        .config_layer_stack
        .layers_high_to_low()
        .find(|layer| layer.config.get(key).is_some())?;
    is_launch_source(&layer.name).then(|| &layer.config[key])
}

struct InheritedThreadPermissions {
    approval_policy: Option<codex_app_server_protocol::AskForApproval>,
    approvals_reviewer: Option<codex_app_server_protocol::ApprovalsReviewer>,
    sandbox: Option<codex_app_server_protocol::SandboxMode>,
    permissions: Option<String>,
    explicit_permissions: bool,
    runtime_workspace_roots: Option<Vec<LegacyAppPathString>>,
}

// Fork and resume both inherit approvals. Fork keeps the launch sandbox and
// workspace roots, while resume changes those only when explicitly requested.
fn inherited_thread_permissions(
    config: &Config,
    overrides: &ConfigOverrides,
) -> std::io::Result<InheritedThreadPermissions> {
    let mut permissions = permissions_selection_from_config(config);
    let mut sandbox = if permissions.is_none() {
        sandbox_mode_from_permission_profile(
            &config.permissions.effective_permission_profile(),
            config.cwd.as_path(),
        )
    } else {
        None
    };
    // Only explicit approval choices should override the source thread.
    let mut explicit_approval_policy = overrides.approval_policy.is_some();
    let mut explicit_reviewer = overrides.approvals_reviewer.is_some();
    let mut explicit_permissions = overrides.sandbox_mode.is_some();
    let mut runtime_workspace_roots = None;
    for layer in config
        .config_layer_stack
        .layers_high_to_low()
        .filter(|layer| is_launch_source(&layer.name))
    {
        explicit_approval_policy |= layer.config.get("approval_policy").is_some();
        explicit_reviewer |= layer.config.get("approvals_reviewer").is_some();
        let legacy_workspace = layer
            .config
            .get("sandbox_workspace_write")
            .filter(|_| sandbox == Some(codex_app_server_protocol::SandboxMode::WorkspaceWrite));
        explicit_permissions |= layer.config.get("sandbox_mode").is_some()
            || layer.config.get("default_permissions").is_some()
            || legacy_workspace.is_some();
        if legacy_workspace
            .and_then(|settings| settings.get("writable_roots"))
            .is_some()
        {
            runtime_workspace_roots =
                Some(LegacyAppPathString::from_abs_paths(&config.workspace_roots));
        }
    }
    // If requirements downgraded an explicit sandbox to read-only, the server
    // must validate the original selector with the saved approval policy. Sending
    // the fallback would hide a disallowed full-access request paired with Never.
    if explicit_permissions && sandbox == Some(codex_app_server_protocol::SandboxMode::ReadOnly) {
        let layers = &config.config_layer_stack;
        let toml = codex_core::config::deserialize_config_toml_with_base(
            layers.effective_config(),
            config.codex_home.as_path(),
        )?;
        match codex_config::resolve_permission_config(layers, &toml, overrides.sandbox_mode) {
            Some(codex_config::PermissionConfig::Legacy { mode, .. }) => {
                sandbox = Some(mode.into())
            }
            Some(codex_config::PermissionConfig::Named { id }) => {
                permissions = Some(id.to_owned());
                sandbox = None;
            }
            None => {}
        }
    }
    Ok(InheritedThreadPermissions {
        approval_policy: explicit_approval_policy
            .then(|| config.permissions.approval_policy.value().into()),
        approvals_reviewer: explicit_reviewer.then(|| {
            config
                .requested_approvals_reviewer
                .unwrap_or(config.approvals_reviewer)
                .into()
        }),
        sandbox,
        permissions,
        explicit_permissions,
        runtime_workspace_roots,
    })
}

fn thread_resume_params_from_config(
    config: &Config,
    thread_id: String,
    overrides: &ConfigOverrides,
) -> std::io::Result<ThreadResumeParams> {
    let InheritedThreadPermissions {
        approval_policy,
        approvals_reviewer,
        sandbox,
        permissions,
        explicit_permissions,
        runtime_workspace_roots,
    } = inherited_thread_permissions(config, overrides)?;
    Ok(ThreadResumeParams {
        thread_id,
        model: overrides.model.clone(),
        model_provider: overrides.model_provider.clone(),
        cwd: (overrides.cwd.is_some() || runtime_workspace_roots.is_some())
            .then(|| config.cwd.to_string_lossy().into_owned()),
        runtime_workspace_roots,
        approval_policy,
        approvals_reviewer,
        sandbox: sandbox.filter(|_| explicit_permissions),
        permissions: permissions.filter(|_| explicit_permissions),
        config: thread_config_overrides_from_config(config),
        exclude_turns: true,
        ..ThreadResumeParams::default()
    })
}

fn thread_config_overrides_from_config(config: &Config) -> Option<HashMap<String, Value>> {
    let mut overrides = HashMap::new();
    if config.bypass_hook_trust {
        overrides.insert("bypass_hook_trust".into(), Value::Bool(true));
    }
    if let Some(effort) = launch_value(config, "model_reasoning_effort") {
        overrides.insert("model_reasoning_effort".into(), serde_json::json!(effort));
    }
    (!overrides.is_empty()).then_some(overrides)
}

fn permissions_selection_from_config(config: &Config) -> Option<String> {
    config
        .permissions
        .permission_profile_for_launch()
        .map(permission_profile_id_from_active_profile)
}

fn permission_profile_id_from_active_profile(active: ActivePermissionProfile) -> String {
    active.id
}

fn sandbox_mode_from_permission_profile(
    permission_profile: &PermissionProfile,
    cwd: &Path,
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

async fn send_request_with_response<T>(
    client: &AppServerClient,
    request: ClientRequest,
    method: &str,
) -> Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    client.request_typed(request).await.map_err(|err| {
        if method.is_empty() {
            err.to_string()
        } else {
            format!("{method}: {err}")
        }
    })
}

fn session_configured_from_thread_start_response(
    response: &ThreadStartResponse,
    permission_profile: PermissionProfile,
) -> Result<SessionConfiguredEvent, String> {
    session_configured_from_thread_response(
        &response.thread.session_id,
        &response.thread.id,
        response.thread.forked_from_id.as_deref(),
        response.thread.parent_thread_id.as_deref(),
        response.thread.thread_source.clone().map(Into::into),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy.to_core(),
        response.approvals_reviewer.to_core(),
        permission_profile,
        response.active_permission_profile.clone().map(Into::into),
        response.cwd.clone(),
        response.reasoning_effort.clone(),
    )
}

fn session_configured_from_thread_resume_response(
    response: &ThreadResumeResponse,
    permission_profile: PermissionProfile,
) -> Result<SessionConfiguredEvent, String> {
    session_configured_from_thread_response(
        &response.thread.session_id,
        &response.thread.id,
        response.thread.forked_from_id.as_deref(),
        response.thread.parent_thread_id.as_deref(),
        response.thread.thread_source.clone().map(Into::into),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy.to_core(),
        response.approvals_reviewer.to_core(),
        permission_profile,
        response.active_permission_profile.clone().map(Into::into),
        response.cwd.clone(),
        response.reasoning_effort.clone(),
    )
}

fn review_target_to_api(target: ReviewTarget) -> ApiReviewTarget {
    match target {
        ReviewTarget::UncommittedChanges => ApiReviewTarget::UncommittedChanges,
        ReviewTarget::BaseBranch { branch } => ApiReviewTarget::BaseBranch { branch },
        ReviewTarget::Commit { sha, title } => ApiReviewTarget::Commit { sha, title },
        ReviewTarget::Custom { instructions } => ApiReviewTarget::Custom { instructions },
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "session mapping keeps explicit fields"
)]
fn session_configured_from_thread_response(
    session_id: &str,
    thread_id: &str,
    forked_from_id: Option<&str>,
    parent_thread_id: Option<&str>,
    thread_source: Option<codex_protocol::protocol::ThreadSource>,
    thread_name: Option<String>,
    rollout_path: Option<PathBuf>,
    model: String,
    model_provider_id: String,
    service_tier: Option<String>,
    approval_policy: AskForApproval,
    approvals_reviewer: codex_protocol::config_types::ApprovalsReviewer,
    permission_profile: PermissionProfile,
    active_permission_profile: Option<codex_protocol::models::ActivePermissionProfile>,
    cwd: LegacyAppPathString,
    reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
) -> Result<SessionConfiguredEvent, String> {
    let session_id = SessionId::from_string(session_id)
        .map_err(|err| format!("session id `{session_id}` is invalid: {err}"))?;
    let thread_id = ThreadId::from_string(thread_id)
        .map_err(|err| format!("thread id `{thread_id}` is invalid: {err}"))?;
    let forked_from_id = forked_from_id
        .map(ThreadId::from_string)
        .transpose()
        .map_err(|err| format!("forked-from thread id is invalid: {err}"))?;
    let parent_thread_id = parent_thread_id
        .map(ThreadId::from_string)
        .transpose()
        .map_err(|err| format!("parent thread id is invalid: {err}"))?;

    Ok(SessionConfiguredEvent {
        session_id,
        thread_id,
        forked_from_id,
        parent_thread_id,
        thread_source,
        thread_name,
        model,
        model_provider_id,
        service_tier,
        approval_policy,
        approvals_reviewer,
        permission_profile,
        active_permission_profile,
        cwd: AbsolutePathBuf::try_from(cwd).map_err(|err| err.to_string())?,
        reasoning_effort,
        network_proxy: None,
        rollout_path,
    })
}

fn lagged_event_warning_message(skipped: usize) -> String {
    format!("in-process app-server event stream lagged; dropped {skipped} events")
}

fn should_process_notification(
    notification: &ServerNotification,
    thread_id: &str,
    turn_id: &str,
    cloud_turn_started: Option<&mut bool>,
) -> bool {
    match notification {
        ServerNotification::ConfigWarning(_) | ServerNotification::DeprecationNotice(_) => true,
        // TODO(anp) resolve duplicate startup warnings
        ServerNotification::Warning(notification) => notification
            .thread_id
            .as_deref()
            .is_none_or(|candidate| candidate == thread_id),
        ServerNotification::AuthRecoveryStarted(notification)
        | ServerNotification::AuthRecoveryCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::Error(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::HookCompleted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::HookStarted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::ItemCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ItemStarted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::RawResponseItemCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::McpToolCallProgress(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelRerouted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelVerification(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ThreadTokenUsageUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        ServerNotification::TurnDiffUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnPlanUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnStarted(notification) => {
            // Cloud may deliver duplicate starts for the admitted turn.
            notification.thread_id == thread_id
                && notification.turn.id == turn_id
                && !cloud_turn_started.is_some_and(|seen| std::mem::replace(seen, true))
        }
        _ => false,
    }
}

async fn maybe_backfill_turn_completed_items(
    thread_ephemeral: bool,
    history_mode: ThreadHistoryMode,
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
    notification: &mut ServerNotification,
) -> anyhow::Result<()> {
    // In-process delivery may drop non-terminal item notifications under backpressure while still
    // guaranteeing `turn/completed`. Recover the completed turn's items before shutdown.
    if !should_backfill_turn_completed_items(thread_ephemeral, notification) {
        return Ok(());
    }

    let ServerNotification::TurnCompleted(payload) = notification else {
        return Ok(());
    };

    if history_mode == ThreadHistoryMode::Paginated {
        let completion_items = payload.turn.items.clone();
        let mut items = Vec::new();
        let mut cursor = None;
        let mut seen_cursors = HashSet::new();
        loop {
            let page: ThreadItemsListResponse = match client
                .request_typed(ClientRequest::ThreadItemsList {
                    request_id: request_ids.next(),
                    params: ThreadItemsListParams {
                        thread_id: payload.thread_id.clone(),
                        defer_images: false,
                        turn_id: Some(payload.turn.id.clone()),
                        cursor,
                        limit: None,
                        sort_direction: None,
                        defer_output: None,
                    },
                })
                .await
            {
                Ok(page) => page,
                Err(err) => {
                    anyhow::bail!("thread/items/list failed during turn completion: {err}");
                }
            };
            for entry in page.data {
                match ThreadItem::try_from(entry) {
                    Ok(item) => items.push(item),
                    Err(err) => {
                        anyhow::bail!(
                            "thread/items/list returned an incomplete item during turn completion: {err}"
                        );
                    }
                }
            }
            let Some(next) = page.next_cursor else { break };
            if !seen_cursors.insert(next.clone()) {
                anyhow::bail!(
                    "thread/items/list returned a repeated cursor during turn completion"
                );
            }
            cursor = Some(ThreadItemsListCursor::Opaque(next));
        }
        for completion_item in completion_items {
            if let Some(item) = items
                .iter_mut()
                .find(|item| item.id() == completion_item.id())
            {
                *item = completion_item;
            } else {
                items.push(completion_item);
            }
        }
        payload.turn.items = items;
        return Ok(());
    }

    let response = send_request_with_response::<ThreadReadResponse>(
        client,
        ClientRequest::ThreadRead {
            request_id: request_ids.next(),
            params: ThreadReadParams {
                thread_id: payload.thread_id.clone(),
                include_turns: true,
            },
        },
        "thread/read",
    )
    .await;

    match response {
        Ok(response) => {
            if let Some(items) = turn_items_for_thread(&response.thread, &payload.turn.id) {
                payload.turn.items = items;
            }
        }
        Err(err) => {
            warn!("thread/read failed while backfilling turn items for turn completion: {err}");
        }
    }
    Ok(())
}

/// Returns true only when `exec` can safely recover missing turn items from
/// rollout-backed thread history.
fn should_backfill_turn_completed_items(
    thread_ephemeral: bool,
    notification: &ServerNotification,
) -> bool {
    let ServerNotification::TurnCompleted(payload) = notification else {
        return false;
    };

    !thread_ephemeral && payload.turn.items_view != codex_app_server_protocol::TurnItemsView::Full
}

fn turn_items_for_thread(
    thread: &AppServerThread,
    turn_id: &str,
) -> Option<Vec<codex_app_server_protocol::ThreadItem>> {
    thread
        .turns
        .iter()
        .find(|turn| turn.id == turn_id)
        .map(|turn| turn.items.clone())
}

fn all_thread_source_kinds() -> Vec<ThreadSourceKind> {
    vec![
        ThreadSourceKind::Cli,
        ThreadSourceKind::VsCode,
        ThreadSourceKind::Exec,
        ThreadSourceKind::AppServer,
        ThreadSourceKind::SubAgent,
        ThreadSourceKind::SubAgentReview,
        ThreadSourceKind::SubAgentCompact,
        ThreadSourceKind::SubAgentThreadSpawn,
        ThreadSourceKind::SubAgentOther,
        ThreadSourceKind::Unknown,
    ]
}

async fn latest_thread_cwd(thread: &AppServerThread) -> PathBuf {
    if let Some(path) = thread.path.as_deref()
        && let Some(cwd) = parse_latest_turn_context_cwd(path).await
    {
        return cwd;
    }
    thread.cwd.to_path_buf()
}

async fn parse_latest_turn_context_cwd(path: &Path) -> Option<PathBuf> {
    let path = path.to_path_buf();
    let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        let reader =
            codex_rollout::open_rollout_seekable_reader(&path, || stop.is_closed()).ok()?;
        let mut scanner = codex_rollout::ReverseJsonlScanner::new(reader).ok()?;
        while let Some(outcome) = scanner.scan_next_rollout_line().ok()? {
            if let codex_rollout::ScanOutcome::Parsed(RolloutLine {
                item: RolloutItem::TurnContext(item),
                ..
            }) = outcome
            {
                return Some(item.cwd.into_path_buf());
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    drop(keep_running);
    result
}

fn cwds_match(current_cwd: &Path, session_cwd: &Path) -> bool {
    path_utils::paths_match_after_normalization(current_cwd, session_cwd)
}

async fn resolve_resume_thread_id(
    client: &AppServerClient,
    config: &Config,
    state_db: Option<&StateDbHandle>,
    args: &crate::cli::ResumeArgs,
) -> anyhow::Result<Option<String>> {
    let model_providers = resume_lookup_model_providers(config, args);

    if args.last {
        let mut use_state_db_only = state_db.is_some();
        let mut cursor = None;
        loop {
            let response: ThreadListResponse = send_request_with_response(
                client,
                ClientRequest::ThreadList {
                    request_id: RequestId::Integer(0),
                    params: ThreadListParams {
                        include_attached_threads: false,
                        current_account_only: true,
                        included_thread_ids: None,
                        excluded_thread_ids: None,
                        attached_to_thread_id: None,
                        originators: None,
                        cursor,
                        limit: Some(100),
                        sort_key: Some(ThreadSortKey::UpdatedAt),
                        sort_direction: None,
                        model_providers: model_providers.clone(),
                        source_kinds: Some(all_thread_source_kinds()),
                        archived: Some(false),
                        section_id: None,
                        project_id: None,
                        parent_thread_id: None,
                        ancestor_thread_id: None,
                        cwd: None,
                        use_state_db_only,
                        search_term: None,
                    },
                },
                "thread/list",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            for thread in response.data {
                if use_state_db_only && let Some(path) = thread.path.as_deref() {
                    let Ok(session_meta) = read_session_meta_line(path).await else {
                        continue;
                    };
                    if session_meta.meta.id.to_string() != thread.id {
                        continue;
                    }
                }
                let latest_cwd = latest_thread_cwd(&thread).await;
                if args.all || cwds_match(config.cwd.as_path(), latest_cwd.as_path()) {
                    // A usable SQLite candidate is authoritative. Scanning is reserved for a
                    // complete miss so successful `--last` lookups avoid auditing every rollout.
                    return Ok(Some(thread.id));
                }
            }
            let Some(next_cursor) = response.next_cursor else {
                if use_state_db_only {
                    // Repair from rollouts before giving up on a missing SQLite match.
                    use_state_db_only = false;
                    cursor = None;
                    continue;
                }
                return Ok(None);
            };
            cursor = Some(next_cursor);
        }
    }

    let Some(session_id) = args.session_id.as_deref() else {
        return Ok(None);
    };
    if Uuid::parse_str(session_id).is_ok() {
        return Ok(Some(session_id.to_string()));
    }
    if let Some(state_db) = state_db {
        let cwd = (!args.all).then_some(config.cwd.as_path());
        let resolved = state_db
            .find_thread_by_exact_title(
                session_id,
                &[],
                /*model_providers*/ None,
                /*archived_only*/ false,
                cwd,
            )
            .await?;
        if let Some(thread) = resolved {
            return Ok(Some(thread.id.to_string()));
        }
        if let Some((_, session_meta)) =
            find_thread_meta_by_name_str(&config.codex_home, session_id, Some(state_db.as_ref()))
                .await?
            && (args.all || cwds_match(config.cwd.as_path(), &session_meta.meta.cwd))
        {
            return Ok(Some(session_meta.meta.id.to_string()));
        }
    }

    let mut cursor = None;
    loop {
        let response: ThreadListResponse = send_request_with_response(
            client,
            ClientRequest::ThreadList {
                request_id: RequestId::Integer(0),
                params: ThreadListParams {
                    include_attached_threads: false,
                    current_account_only: false,
                    included_thread_ids: None,
                    excluded_thread_ids: None,
                    attached_to_thread_id: None,
                    originators: None,
                    cursor,
                    limit: Some(100),
                    sort_key: Some(ThreadSortKey::UpdatedAt),
                    sort_direction: None,
                    model_providers: model_providers.clone(),
                    source_kinds: Some(all_thread_source_kinds()),
                    archived: Some(false),
                    section_id: None,
                    project_id: None,
                    parent_thread_id: None,
                    ancestor_thread_id: None,
                    cwd: None,
                    use_state_db_only: false,
                    search_term: Some(session_id.to_string()),
                },
            },
            "thread/list",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        for thread in response.data {
            if thread.name.as_deref() != Some(session_id) {
                continue;
            }
            let latest_cwd = latest_thread_cwd(&thread).await;
            if args.all || cwds_match(config.cwd.as_path(), latest_cwd.as_path()) {
                return Ok(Some(thread.id));
            }
        }
        let Some(next_cursor) = response.next_cursor else {
            return Ok(None);
        };
        cursor = Some(next_cursor);
    }
}

fn resume_lookup_model_providers(
    config: &Config,
    args: &crate::cli::ResumeArgs,
) -> Option<Vec<String>> {
    if args.last {
        Some(vec![config.model_provider_id.clone()])
    } else {
        None
    }
}

fn canceled_mcp_server_elicitation_response(
    request: &McpServerElicitationRequest,
) -> Result<Value, String> {
    let tool_approval = matches!(request, McpServerElicitationRequest::Form { meta: Some(meta), .. }
        if meta.get(APPROVAL_KIND_KEY).and_then(Value::as_str) == Some(APPROVAL_KIND_MCP_TOOL_CALL));
    serde_json::to_value(McpServerElicitationRequestResponse {
        action: McpServerElicitationAction::Cancel,
        content: None,
        meta: tool_approval.then(|| {
            serde_json::json!({
                CANCELLATION_REASON_KEY: McpApprovalCancellationReason::NonInteractive,
            })
        }),
    })
    .map_err(|err| format!("failed to encode mcp elicitation response: {err}"))
}

async fn request_shutdown(
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
    thread_id: &str,
) -> Result<(), String> {
    let request = ClientRequest::ThreadUnsubscribe {
        request_id: request_ids.next(),
        params: ThreadUnsubscribeParams {
            thread_id: thread_id.to_string(),
        },
    };
    send_request_with_response::<ThreadUnsubscribeResponse>(client, request, "thread/unsubscribe")
        .await
        .map(|_| ())
}

async fn resolve_server_request(
    client: &AppServerClient,
    request_id: RequestId,
    value: serde_json::Value,
    method: &str,
) -> Result<(), String> {
    client
        .resolve_server_request(request_id, value)
        .await
        .map_err(|err| format!("failed to resolve `{method}` server request: {err}"))
}

async fn reject_server_request(
    client: &AppServerClient,
    request_id: RequestId,
    method: &str,
    reason: String,
) -> Result<(), String> {
    client
        .reject_server_request(
            request_id,
            JSONRPCErrorError {
                code: -32000,
                message: reason,
                data: None,
            },
        )
        .await
        .map_err(|err| format!("failed to reject `{method}` server request: {err}"))
}

fn server_request_method_name(request: &ServerRequest) -> String {
    serde_json::to_value(request)
        .ok()
        .and_then(|value| {
            value
                .get("method")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

async fn handle_server_request(
    client: &AppServerClient,
    request: ServerRequest,
    error_seen: &mut bool,
) {
    let method = server_request_method_name(&request);
    let handle_result = match request {
        ServerRequest::McpServerElicitationRequest { request_id, params } => {
            // Exec auto-cancels elicitation instead of surfacing it
            // interactively. Preserve that behavior for attached subagent
            // threads too so we do not turn a cancel into a decline/error.
            match canceled_mcp_server_elicitation_response(&params.request) {
                Ok(value) => {
                    resolve_server_request(
                        client,
                        request_id,
                        value,
                        "mcpServer/elicitation/request",
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        }
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "command execution approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::FileChangeRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "file change approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::ToolRequestUserInput { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "request_user_input is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::DynamicToolCall { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "dynamic tool calls are not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::ChatgptAuthTokensRefresh { request_id, .. } => {
            reject_server_request(
                client,
                request_id,
                &method,
                "chatgpt auth token refresh is not supported in exec mode".to_string(),
            )
            .await
        }
        ServerRequest::AttestationGenerate { request_id, .. } => {
            reject_server_request(
                client,
                request_id,
                &method,
                "attestation generation is not supported in exec mode".to_string(),
            )
            .await
        }
        ServerRequest::ApplyPatchApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "apply_patch approval is not supported in exec mode for thread `{}`",
                    params.conversation_id
                ),
            )
            .await
        }
        ServerRequest::ExecCommandApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "exec command approval is not supported in exec mode for thread `{}`",
                    params.conversation_id
                ),
            )
            .await
        }
        ServerRequest::PermissionsRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                &method,
                format!(
                    "permissions approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
    };

    if let Err(err) = handle_result {
        *error_seen = true;
        warn!("{err}");
    }
}

fn load_output_schema(path: Option<PathBuf>) -> Option<Value> {
    let path = path?;

    let schema_str = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) => {
            eprintln!(
                "Failed to read output schema file {}: {err}",
                path.display()
            );
            std::process::exit(1);
        }
    };

    match serde_json::from_str::<Value>(&schema_str) {
        Ok(value) => Some(value),
        Err(err) => {
            eprintln!(
                "Output schema file {} is not valid JSON: {err}",
                path.display()
            );
            std::process::exit(1);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptDecodeError {
    InvalidUtf8 { valid_up_to: usize },
    InvalidUtf16 { encoding: &'static str },
    UnsupportedBom { encoding: &'static str },
}

impl std::fmt::Display for PromptDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PromptDecodeError::InvalidUtf8 { valid_up_to } => write!(
                f,
                "input is not valid UTF-8 (invalid byte at offset {valid_up_to}). Convert it to UTF-8 and retry (e.g., `iconv -f <ENC> -t UTF-8 prompt.txt`)."
            ),
            PromptDecodeError::InvalidUtf16 { encoding } => write!(
                f,
                "input looked like {encoding} but could not be decoded. Convert it to UTF-8 and retry."
            ),
            PromptDecodeError::UnsupportedBom { encoding } => write!(
                f,
                "input appears to be {encoding}. Convert it to UTF-8 and retry."
            ),
        }
    }
}

fn decode_prompt_bytes(input: &[u8]) -> Result<String, PromptDecodeError> {
    let input = input.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(input);

    if input.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Err(PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32LE",
        });
    }

    if input.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32BE",
        });
    }

    if let Some(rest) = input.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, "UTF-16LE", u16::from_le_bytes);
    }

    if let Some(rest) = input.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, "UTF-16BE", u16::from_be_bytes);
    }

    std::str::from_utf8(input)
        .map(str::to_string)
        .map_err(|e| PromptDecodeError::InvalidUtf8 {
            valid_up_to: e.valid_up_to(),
        })
}

fn decode_utf16(
    input: &[u8],
    encoding: &'static str,
    decode_unit: fn([u8; 2]) -> u16,
) -> Result<String, PromptDecodeError> {
    if !input.len().is_multiple_of(2) {
        return Err(PromptDecodeError::InvalidUtf16 { encoding });
    }

    let (units, _) = input.as_chunks();
    let units: Vec<_> = units.iter().copied().map(decode_unit).collect();

    String::from_utf16(&units).map_err(|_| PromptDecodeError::InvalidUtf16 { encoding })
}

fn read_prompt_from_stdin(behavior: StdinPromptBehavior) -> Option<String> {
    let stdin_is_terminal = std::io::stdin().is_terminal();

    match behavior {
        StdinPromptBehavior::RequiredIfPiped if stdin_is_terminal => {
            eprintln!(
                "No prompt provided. Either specify one as an argument or pipe the prompt into stdin."
            );
            std::process::exit(1);
        }
        StdinPromptBehavior::RequiredIfPiped => {
            eprintln!("Reading prompt from stdin...");
        }
        StdinPromptBehavior::Forced => {}
        StdinPromptBehavior::OptionalAppend if stdin_is_terminal => return None,
        StdinPromptBehavior::OptionalAppend => {
            eprintln!("Reading additional input from stdin. Close stdin to start the turn.");
        }
    }

    let mut bytes = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut bytes) {
        eprintln!("Failed to read prompt from stdin: {e}");
        std::process::exit(1);
    }

    let buffer = match decode_prompt_bytes(&bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to read prompt from stdin: {e}");
            std::process::exit(1);
        }
    };

    if buffer.trim().is_empty() {
        match behavior {
            StdinPromptBehavior::OptionalAppend => None,
            StdinPromptBehavior::RequiredIfPiped | StdinPromptBehavior::Forced => {
                eprintln!("No prompt provided via stdin.");
                std::process::exit(1);
            }
        }
    } else {
        Some(buffer)
    }
}

fn prompt_with_stdin_context(prompt: &str, stdin_text: &str) -> String {
    let mut combined = format!("{prompt}\n\n<stdin>\n{stdin_text}");
    if !stdin_text.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str("</stdin>");
    combined
}

fn resolve_prompt(prompt_arg: Option<String>) -> String {
    match prompt_arg {
        Some(p) if p != "-" => p,
        maybe_dash => {
            let behavior = if matches!(maybe_dash.as_deref(), Some("-")) {
                StdinPromptBehavior::Forced
            } else {
                StdinPromptBehavior::RequiredIfPiped
            };
            let Some(prompt) = read_prompt_from_stdin(behavior) else {
                unreachable!("required stdin prompt should produce content");
            };
            prompt
        }
    }
}

fn resolve_prompt_with_stdin_context(prompt_arg: Option<String>) -> String {
    match prompt_arg {
        Some(prompt) if prompt != "-" => {
            if let Some(stdin_text) = read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend) {
                prompt_with_stdin_context(&prompt, &stdin_text)
            } else {
                prompt
            }
        }
        maybe_dash => resolve_prompt(maybe_dash),
    }
}

fn build_review_request(args: &ReviewArgs) -> anyhow::Result<ReviewRequest> {
    let target = if args.uncommitted {
        ReviewTarget::UncommittedChanges
    } else if let Some(branch) = args.base.clone() {
        ReviewTarget::BaseBranch { branch }
    } else if let Some(sha) = args.commit.clone() {
        ReviewTarget::Commit {
            sha,
            title: args.commit_title.clone(),
        }
    } else if let Some(prompt_arg) = args.prompt.clone() {
        let prompt = resolve_prompt(Some(prompt_arg)).trim().to_string();
        if prompt.is_empty() {
            anyhow::bail!("Review prompt cannot be empty");
        }
        ReviewTarget::Custom {
            instructions: prompt,
        }
    } else {
        anyhow::bail!(
            "Specify --uncommitted, --base, --commit, or provide custom review instructions"
        );
    };

    Ok(ReviewRequest {
        target,
        user_facing_hint: None,
    })
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
