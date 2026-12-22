//! Shared implementation for `codex archive`, `codex delete`, and `codex unarchive`.
//!
//! The CLI commands are thin app-server clients: resolve a user-provided UUID or exact session
//! name, then call the corresponding app-server RPC.
//! Explicit remote session commands, including queue, leave authentication and execution to
//! the selected server without initializing the caller's credentials or runtime.

use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::Cli;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ThreadParamsMode;
use crate::legacy_core::config::ConfigBuilder;
use crate::legacy_core::config::ConfigOverrides;
use crate::legacy_core::config::load_config_toml_with_layer_stack;
use crate::legacy_core::config::resolve_oss_provider;
use crate::legacy_core::config::resolve_profile_v2_config_path;
use crate::named_session_lookup::LabelVerification;
use crate::named_session_lookup::SessionCollection;
use crate::named_session_lookup::display_label;
use crate::named_session_lookup::lookup;
use codex_app_server_protocol::Thread as AppServerThread;
use codex_app_server_protocol::ThreadSourceKind;
use codex_arg0::Arg0DispatchPaths;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLoadOptions;
use codex_config::LoaderOverrides;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimeOptions;
use codex_protocol::ThreadId;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_home_dir::find_codex_home;
use codex_utils_oss::get_default_model_for_oss_provider;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use color_eyre::eyre::eyre;

use super::RemoteAppServerEndpoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteConfirmation {
    Prompt,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionArchiveAction {
    Archive,
    Delete(DeleteConfirmation),
    Unarchive,
}

pub struct SessionArchiveCommandOptions {
    pub cli: Cli,
    pub arg0_paths: Arg0DispatchPaths,
    pub explicit_remote_endpoint: Option<RemoteAppServerEndpoint>,
}

fn success_message(
    action: SessionArchiveAction,
    session_id: ThreadId,
    session_name: Option<&str>,
) -> String {
    let action = match action {
        SessionArchiveAction::Archive => "Archived",
        SessionArchiveAction::Delete(_) => "Deleted",
        SessionArchiveAction::Unarchive => "Unarchived",
    };
    match session_name {
        Some(name) => format!("{action} session {name} ({session_id})."),
        None => format!("{action} session {session_id}."),
    }
}

struct ResolvedSessionTarget {
    session_id: ThreadId,
    session_name: Option<String>,
}

pub async fn run_session_archive_command(
    action: SessionArchiveAction,
    target: String,
    options: SessionArchiveCommandOptions,
) -> Result<String> {
    let codex_home = find_codex_home().wrap_err("failed to find Codex home")?;
    let mut app_server = start_app_server_for_session_command(
        options,
        codex_home.to_path_buf(),
        SessionCommand::Archive,
    )
    .await?;
    run_session_archive_action_with_app_server(
        &mut app_server,
        codex_home.as_path(),
        action,
        &target,
    )
    .await
}

async fn run_session_archive_action_with_app_server(
    app_server: &mut AppServerSession,
    codex_home: &Path,
    action: SessionArchiveAction,
    target: &str,
) -> Result<String> {
    let resolved = resolve_session_target(app_server, codex_home, action, target).await?;
    let session_name = match action {
        SessionArchiveAction::Archive => {
            app_server.thread_archive(resolved.session_id).await?;
            resolved.session_name
        }
        SessionArchiveAction::Delete(confirmation) => {
            if matches!(confirmation, DeleteConfirmation::Prompt)
                && !confirm_session_delete(&resolved)?
            {
                return Ok("Delete cancelled.".to_string());
            }
            app_server.thread_delete(resolved.session_id).await?;
            resolved.session_name
        }
        SessionArchiveAction::Unarchive => {
            let thread = app_server.thread_unarchive(resolved.session_id).await?;
            thread.name.or(resolved.session_name)
        }
    };
    Ok(success_message(
        action,
        resolved.session_id,
        session_name.as_deref(),
    ))
}

async fn resolve_session_target(
    app_server: &mut AppServerSession,
    codex_home: &Path,
    action: SessionArchiveAction,
    target: &str,
) -> Result<ResolvedSessionTarget> {
    if let Ok(session_id) = ThreadId::from_string(target) {
        if matches!(
            action,
            SessionArchiveAction::Delete(DeleteConfirmation::Prompt)
        ) {
            let thread = app_server
                .thread_read(session_id, /*include_turns*/ false)
                .await
                .with_context(|| {
                    format!("No active or archived session found matching '{target}'.")
                })?;
            return Ok(ResolvedSessionTarget {
                session_id,
                session_name: thread.name,
            });
        }
        return Ok(ResolvedSessionTarget {
            session_id,
            session_name: None,
        });
    }

    let (search_scope, collections): (&str, &[SessionCollection]) = match action {
        SessionArchiveAction::Archive => ("active", &[SessionCollection::Active]),
        SessionArchiveAction::Delete(_) => (
            "active or archived",
            &[SessionCollection::Active, SessionCollection::Archived],
        ),
        SessionArchiveAction::Unarchive => ("archived", &[SessionCollection::Archived]),
    };
    let mut source_kinds = super::resume_source_kinds(/*include_non_interactive*/ false);
    // Remote servers don't expose whether an exec name was explicitly assigned.
    // Keep their interactive lookup and pagination unchanged.
    if !app_server.uses_remote_workspace() {
        source_kinds.push(ThreadSourceKind::Exec);
    }
    if let Some(thread) = lookup(
        app_server,
        codex_home,
        target,
        collections,
        &[source_kinds],
        /*model_providers*/ None,
        LabelVerification::ReadThreadWithNamedExec,
    )
    .await?
    {
        return session_target_from_app_server_thread(thread);
    }
    Err(eyre!(
        "No {search_scope} session found matching '{target}'."
    ))
}

fn session_target_from_app_server_thread(thread: AppServerThread) -> Result<ResolvedSessionTarget> {
    let session_id = ThreadId::from_string(&thread.id)
        .wrap_err_with(|| format!("app server returned invalid session id `{}`", thread.id))?;
    Ok(ResolvedSessionTarget {
        session_id,
        session_name: Some(display_label(&thread).to_string()),
    })
}

fn confirm_session_delete(target: &ResolvedSessionTarget) -> Result<bool> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(eyre!(
            "cannot confirm session deletion without an interactive terminal; rerun with --force and a session UUID"
        ));
    }

    let mut stderr = std::io::stderr().lock();
    match target.session_name.as_deref() {
        Some(name) => writeln!(
            stderr,
            "Permanently delete session '{name}' ({})?",
            target.session_id
        ),
        None => writeln!(stderr, "Permanently delete session {}?", target.session_id),
    }?;
    writeln!(
        stderr,
        "This cannot be undone. Subagent threads will also be deleted."
    )?;
    write!(stderr, "Continue? [y/N]: ")?;
    stderr.flush()?;

    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let answer = input.trim();
    Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

#[derive(PartialEq, Eq)]
pub(super) enum SessionCommand {
    Archive,
    Queue,
}

pub(super) async fn start_app_server_for_session_command(
    options: SessionArchiveCommandOptions,
    codex_home: PathBuf,
    command: SessionCommand,
) -> Result<AppServerSession> {
    let SessionArchiveCommandOptions {
        cli,
        arg0_paths,
        explicit_remote_endpoint,
    } = options;
    if cli.no_daemon && explicit_remote_endpoint.is_some() {
        return Err(eyre!("--no-daemon cannot be used with --remote."));
    }
    let mut loader_overrides = LoaderOverrides::default();
    let strict_config = cli.strict_config;
    let raw_overrides = cli.config_overrides.raw_overrides.clone();
    let overrides_cli = CliConfigOverrides { raw_overrides };
    let cli_kv_overrides = overrides_cli
        .parse_overrides()
        .map_err(|err| eyre!("failed to parse -c overrides: {err}"))?;
    if let Some(profile_v2) = cli.config_profile_v2.as_ref() {
        loader_overrides.user_config_path = Some(resolve_profile_v2_config_path(
            codex_home.as_path(),
            profile_v2,
        ));
        loader_overrides.user_config_profile = Some(profile_v2.clone());
    }

    loader_overrides.ignore_login_requirements = explicit_remote_endpoint.is_some();
    let load = async |cwd: Option<&AbsolutePathBuf>, cloud_config_bundle| {
        load_config_toml_with_layer_stack(
            &codex_home,
            cwd,
            cli_kv_overrides.clone(),
            ConfigLoadOptions {
                loader_overrides: loader_overrides.clone(),
                strict_config,
                cloud_config_bundle,
            },
        )
        .await
    };
    if let Some(endpoint) = explicit_remote_endpoint {
        // The remote server owns login, execution, and the requested working directory.
        let bootstrap = load(
            Some(&AbsolutePathBuf::current_dir()?),
            CloudConfigBundleLoader::default(),
        )
        .await
        .wrap_err("failed to load config.toml")?;
        crate::legacy_core::config::validate_client_config(&bootstrap.config_toml)
            .wrap_err("failed to load config.toml")?;
        return Ok(AppServerSession::new(
            crate::backend_id::BackendId::new(),
            super::connect_remote_app_server(endpoint).await?,
            ThreadParamsMode::Remote,
        )
        .with_remote_cwd_override(cli.cwd.clone()));
    }

    let workload_identity_selected = codex_login::is_workload_identity_selected();
    let reuse_implicit_local_daemon = !cli.no_daemon
        && !workload_identity_selected
        && super::daemon_startup::config_exclusion(
            &cli_kv_overrides,
            &loader_overrides,
            strict_config,
            cli.bypass_hook_trust,
        )
        .is_none();
    let default_daemon = if reuse_implicit_local_daemon {
        super::maybe_probe_default_daemon_socket(codex_home.as_path()).await
    } else {
        None
    };
    let mut app_server_target = super::app_server_target_for_launch(
        /*cloud*/ false,
        explicit_remote_endpoint,
        default_daemon,
        reuse_implicit_local_daemon,
        workload_identity_selected,
        std::env::var_os(codex_exec_server::CODEX_EXEC_SERVER_URL_ENV_VAR).as_deref(),
    )?;
    // Discovery starts no connections. A remote executor owns its cwd, but an
    // incomplete executor environment must not block an existing daemon.
    let prepared_environment_manager = EnvironmentManager::prepare_from_env()
        .await
        .wrap_err("failed to discover execution environments");
    if matches!(app_server_target, super::AppServerTarget::Embedded)
        && let Err(err) = prepared_environment_manager
    {
        return Err(err);
    }
    let config_cwd = super::config_cwd_for_app_server_target(
        cli.cwd.as_deref(),
        &app_server_target,
        prepared_environment_manager.as_ref().map_or(
            /*default*/ true,
            codex_exec_server::PreparedEnvironmentManager::default_environment_is_remote,
        ),
    )
    .wrap_err("failed to resolve config cwd")?;

    let embedded_network_policy =
        codex_app_server_client::EmbeddedNetworkPolicy::load(&loader_overrides).await;

    let bootstrap_config = load(config_cwd.as_ref(), CloudConfigBundleLoader::default())
        .await
        .wrap_err("failed to load config.toml")?;
    let config_toml = &bootstrap_config.config_toml;
    let cloud_config_bundle = super::cloud_config_bundle_for_app_server_target(
        &app_server_target,
        &bootstrap_config,
        codex_home.as_path(),
        &embedded_network_policy,
        /*resolution*/ None,
    )
    .await?;

    if matches!(
        app_server_target,
        super::AppServerTarget::LocalDaemon { .. }
    ) {
        // Match embedded project lookup, allowing executor-only directories to be absent locally.
        let client_cwd = match cli
            .cwd
            .as_deref()
            .or(loader_overrides.default_cwd.as_deref())
        {
            Some(path) => {
                let cwd = AbsolutePathBuf::relative_to_current_dir(path)?;
                (config_cwd.is_some() || cwd.as_path().is_dir()).then_some(cwd)
            }
            None => Some(AbsolutePathBuf::current_dir()?),
        };
        let client = load(client_cwd.as_ref(), cloud_config_bundle.clone())
            .await
            .wrap_err("failed to load configuration")?;
        crate::legacy_core::config::validate_client_config(&client.config_toml)
            .wrap_err("failed to load configuration")?;
        let prefer_search_mcp = crate::local_settings::client_features(&client)(
            codex_features::Feature::PreferSearchMcp,
        );
        if let Some(server) =
            super::connect_or_fallback(&mut app_server_target, prefer_search_mcp).await?
        {
            return Ok(AppServerSession::new(
                crate::backend_id::BackendId::new(),
                server,
                app_server_target.thread_params_mode(),
            ));
        }
    }

    let prepared_environment_manager = prepared_environment_manager?;
    let local_runtime_paths = ExecServerRuntimeOptions::from_optional_paths(
        arg0_paths.codex_self_exe.clone(),
        arg0_paths.codex_linux_sandbox_exe.clone(),
    )
    .wrap_err("failed to resolve local runtime paths")?;
    let model_provider = if cli.oss {
        resolve_oss_provider(cli.oss_provider.as_deref(), config_toml)
    } else {
        None
    };
    let model = cli.model.clone().or_else(|| {
        model_provider
            .as_deref()
            .and_then(get_default_model_for_oss_provider)
            .map(ToOwned::to_owned)
    });
    let config = ConfigBuilder::default()
        .cli_overrides(cli_kv_overrides.clone())
        .harness_overrides(ConfigOverrides {
            model,
            cwd: cli.cwd.clone(),
            model_provider,
            codex_self_exe: arg0_paths.codex_self_exe.clone(),
            codex_linux_sandbox_exe: arg0_paths.codex_linux_sandbox_exe.clone(),
            show_raw_agent_reasoning: cli.oss.then_some(true),
            bypass_hook_trust: cli.bypass_hook_trust.then_some(true),
            ..Default::default()
        })
        .loader_overrides(loader_overrides.clone())
        .strict_config(strict_config)
        .cloud_config_bundle(cloud_config_bundle.clone())
        .build()
        .await
        .wrap_err("failed to load configuration")?;
    let environment_manager = Arc::new(
        prepared_environment_manager
            .build(
                Some(local_runtime_paths),
                embedded_network_policy.bind(config.http_client_factory()),
            )
            .wrap_err("failed to initialize environment manager")?,
    );
    // A daemon can reject initialization but still own local storage.
    if command == SessionCommand::Queue {
        super::session_queue_commands::ensure_no_local_daemon(&codex_home).await?;
    }
    let app_server = super::start_embedded_app_server(
        arg0_paths,
        config,
        cli_kv_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        codex_feedback::CodexFeedback::new(),
        environment_manager,
        embedded_network_policy,
        &mut codex_app_server_client::EmbeddedStorage::default(),
    )
    .await?;
    Ok(AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::InProcess(app_server),
        app_server_target.thread_params_mode(),
    ))
}

#[cfg(test)]
#[path = "session_archive_commands_tests.rs"]
mod tests;
