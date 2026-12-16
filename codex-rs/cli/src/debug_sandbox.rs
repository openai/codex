mod cloud_config;
#[cfg(target_os = "macos")]
mod pid_tracker;
#[cfg(target_os = "macos")]
mod seatbelt;

use std::path::PathBuf;
use std::process::Stdio;

use anyhow::Context as _;
use codex_app_server::in_process::EmbeddedNetworkPolicy;
use codex_config::CloudConfigBundleLoader;
use codex_config::LoaderOverrides;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::NetworkProxyAuditMetadata;
use codex_core::config::find_codex_home;
use codex_core::exec_env::create_env;
#[cfg(target_os = "macos")]
use codex_core::spawn::CODEX_SANDBOX_ENV_VAR;
use codex_core::spawn::CODEX_SANDBOX_NETWORK_DISABLED_ENV_VAR;
use codex_core::windows_sandbox::local_binding_policy_for_sandbox;
#[cfg(target_os = "linux")]
use codex_network_proxy::CredentialFileExtraction;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::SandboxEnforcement;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_sandboxing::SandboxCommand;
use codex_sandboxing::SandboxExecutables;
use codex_sandboxing::SandboxManager;
use codex_sandboxing::SandboxNetwork;
use codex_sandboxing::SandboxSelection;
use codex_sandboxing::SandboxTransformRequest;
use codex_sandboxing::SandboxType as SandboxBackend;
use codex_sandboxing::SandboxType::WindowsMxc;
#[cfg(target_os = "linux")]
use codex_sandboxing::linux::credential_files;
use codex_sandboxing::managed_proxy_routing_for_windows_sandbox;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_path_uri::PathUri;
use tokio::process::Child;
use tokio::process::Command as TokioCommand;
use toml::Value as TomlValue;

use crate::LinuxSandboxCommand;
use crate::SeatbeltCommand;
use crate::WindowsCommand;
use crate::exit_status::handle_exit_status;

#[cfg(target_os = "macos")]
use seatbelt::DenialLogger;

#[cfg(target_os = "macos")]
pub async fn run_command_under_seatbelt(
    command: SeatbeltCommand,
    codex_linux_sandbox_exe: Option<PathBuf>,
    loader_overrides: LoaderOverrides,
) -> anyhow::Result<()> {
    let mut launch = start_command_under_seatbelt(
        command,
        codex_linux_sandbox_exe,
        loader_overrides,
        /*piped*/ false,
    )
    .await?;
    launch.wait_and_exit().await
}

/// Starts a local Seatbelt command while retaining its private network proxy until exit.
#[cfg(target_os = "macos")]
pub async fn start_command_under_seatbelt(
    command: SeatbeltCommand,
    codex_linux_sandbox_exe: Option<PathBuf>,
    loader_overrides: LoaderOverrides,
    piped: bool,
) -> anyhow::Result<StartedSandboxChild> {
    let SeatbeltCommand {
        sandbox_state,
        permissions_profile,
        config_profile: _,
        cwd,
        include_managed_config,
        allow_unix_sockets,
        log_denials,
        config_overrides,
        command,
    } = command;
    let managed_requirements_mode = ManagedRequirementsMode::for_profile_invocation(
        &permissions_profile,
        include_managed_config,
    );
    start_command_under_sandbox(
        DebugSandboxConfigOptions {
            sandbox_state,
            permissions_profile,
            cwd,
            managed_requirements_mode,
            loader_overrides,
        },
        command,
        config_overrides,
        codex_linux_sandbox_exe,
        SandboxType::Seatbelt,
        log_denials,
        &allow_unix_sockets,
        piped,
    )
    .await
}

#[cfg(not(target_os = "macos"))]
pub async fn run_command_under_seatbelt(
    _command: SeatbeltCommand,
    _codex_linux_sandbox_exe: Option<PathBuf>,
    _loader_overrides: LoaderOverrides,
) -> anyhow::Result<()> {
    anyhow::bail!("Seatbelt sandbox is only available on macOS");
}

pub async fn run_command_under_linux_sandbox(
    command: LinuxSandboxCommand,
    codex_linux_sandbox_exe: Option<PathBuf>,
    loader_overrides: LoaderOverrides,
) -> anyhow::Result<()> {
    let mut launch = start_command_under_linux_sandbox(
        command,
        codex_linux_sandbox_exe,
        loader_overrides,
        /*piped*/ false,
    )
    .await?;
    launch.wait_and_exit().await
}

/// Start a Linux sandbox child while retaining the resources required for its lifetime.
pub async fn start_command_under_linux_sandbox(
    command: LinuxSandboxCommand,
    codex_linux_sandbox_exe: Option<PathBuf>,
    loader_overrides: LoaderOverrides,
    piped: bool,
) -> anyhow::Result<StartedSandboxChild> {
    let LinuxSandboxCommand {
        transparent_tcp,
        sandbox_state,
        permissions_profile,
        config_profile: _,
        cwd,
        include_managed_config,
        config_overrides,
        command,
    } = command;
    let managed_requirements_mode = ManagedRequirementsMode::for_profile_invocation(
        &permissions_profile,
        include_managed_config,
    );
    start_command_under_sandbox(
        DebugSandboxConfigOptions {
            sandbox_state,
            permissions_profile,
            cwd,
            managed_requirements_mode,
            loader_overrides,
        },
        command,
        config_overrides,
        codex_linux_sandbox_exe,
        SandboxType::Linux { transparent_tcp },
        /*log_denials*/ false,
        &[],
        piped,
    )
    .await
}

pub async fn run_command_under_windows_sandbox(
    command: WindowsCommand,
    codex_linux_sandbox_exe: Option<PathBuf>,
    loader_overrides: LoaderOverrides,
) -> anyhow::Result<()> {
    let WindowsCommand {
        sandbox_state,
        permissions_profile,
        config_profile: _,
        cwd,
        include_managed_config,
        config_overrides,
        command,
    } = command;
    let managed_requirements_mode = ManagedRequirementsMode::for_profile_invocation(
        &permissions_profile,
        include_managed_config,
    );
    run_command_under_sandbox(
        DebugSandboxConfigOptions {
            sandbox_state,
            permissions_profile,
            cwd,
            managed_requirements_mode,
            loader_overrides,
        },
        command,
        config_overrides,
        codex_linux_sandbox_exe,
        SandboxType::Windows,
        /*log_denials*/ false,
        &[],
    )
    .await
}

enum SandboxType {
    #[cfg(target_os = "macos")]
    Seatbelt,
    Linux {
        transparent_tcp: bool,
    },
    Windows,
}

#[derive(Debug)]
struct DebugSandboxConfigOptions {
    sandbox_state: crate::SandboxStateArgs,
    permissions_profile: Option<String>,
    cwd: Option<PathBuf>,
    managed_requirements_mode: ManagedRequirementsMode,
    loader_overrides: LoaderOverrides,
}

#[derive(Debug, Clone, Copy)]
enum ManagedRequirementsMode {
    Include,
    Ignore,
}

impl ManagedRequirementsMode {
    fn for_profile_invocation(
        permissions_profile: &Option<String>,
        include_managed_config: bool,
    ) -> Self {
        if permissions_profile.is_some() && !include_managed_config {
            Self::Ignore
        } else {
            Self::Include
        }
    }
}

async fn run_command_under_sandbox(
    config_options: DebugSandboxConfigOptions,
    command: Vec<String>,
    config_overrides: CliConfigOverrides,
    codex_linux_sandbox_exe: Option<PathBuf>,
    sandbox_type: SandboxType,
    log_denials: bool,
    allow_unix_sockets: &[AbsolutePathBuf],
) -> anyhow::Result<()> {
    let mut launch = start_command_under_sandbox(
        config_options,
        command,
        config_overrides,
        codex_linux_sandbox_exe,
        sandbox_type,
        log_denials,
        allow_unix_sockets,
        /*piped*/ false,
    )
    .await?;
    launch.wait_and_exit().await
}

/// A child and the resources that must be released when that child exits.
pub struct StartedSandboxChild {
    child: Child,
    #[cfg(target_os = "linux")]
    credential_launch: Option<credential_files::Launch>,
    _network_proxy: Option<codex_core::config::StartedNetworkProxy>,
    statsig: Option<std::sync::Arc<codex_core::statsig::StatsigRuntime>>,
    #[cfg(target_os = "macos")]
    denial_logger: Option<DenialLogger>,
}

impl StartedSandboxChild {
    /// Borrow the child without separating it from the proxy that must outlive it.
    pub(crate) fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Preserve the ordinary CLI's exit status and optional denial report.
    async fn wait_and_exit(&mut self) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        let status = match self.credential_launch.take() {
            Some(launch) => launch.wait(&mut self.child).await?,
            None => self.child.wait().await?,
        };
        #[cfg(not(target_os = "linux"))]
        let status = self.child_mut().wait().await?;
        #[cfg(target_os = "macos")]
        if let Some(denial_logger) = self.denial_logger.take() {
            let denials = denial_logger.finish().await;
            eprintln!("\n=== Sandbox denials ===");
            if denials.is_empty() {
                eprintln!("None found.");
            } else {
                for seatbelt::SandboxDenial { name, capability } in denials {
                    eprintln!("({name}) {capability}");
                }
            }
        }
        codex_core::statsig::StatsigRuntime::finish(self.statsig.take()).await;
        handle_exit_status(status);
    }
}

/// Resolve and enforce the original CLI policy before starting a child with its private proxy.
#[expect(
    clippy::too_many_arguments,
    reason = "preserve the existing sandbox invocation inputs"
)]
async fn start_command_under_sandbox(
    mut config_options: DebugSandboxConfigOptions,
    command: Vec<String>,
    config_overrides: CliConfigOverrides,
    codex_linux_sandbox_exe: Option<PathBuf>,
    sandbox_type: SandboxType,
    log_denials: bool,
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        allow(unused_variables)
    )]
    allow_unix_sockets: &[AbsolutePathBuf],
    piped: bool,
) -> anyhow::Result<StartedSandboxChild> {
    let sandbox_state = config_options
        .sandbox_state
        .sandbox_state_json
        .as_deref()
        .map(serde_json::from_str::<codex_mcp::SandboxState>)
        .transpose()
        .map_err(|err| anyhow::anyhow!("invalid --sandbox-state-json value: {err}"))?;
    let sandbox_state_readable_root = config_options
        .sandbox_state
        .sandbox_state_readable_root
        .clone();
    let sandbox_state_disable_network = config_options.sandbox_state.sandbox_state_disable_network;
    let codex_linux_sandbox_exe = match sandbox_state.as_ref() {
        Some(state) => {
            config_options.cwd = Some(
                state
                    .sandbox_cwd
                    .to_abs_path()
                    .context("sandbox state cwd is not native to this host")?
                    .to_path_buf(),
            );
            state
                .codex_linux_sandbox_exe
                .clone()
                .or(codex_linux_sandbox_exe)
        }
        None => codex_linux_sandbox_exe,
    };
    let includes_managed_requirements = sandbox_state.is_none()
        && !config_options.loader_overrides.ignore_managed_requirements
        && matches!(
            config_options.managed_requirements_mode,
            ManagedRequirementsMode::Include
        );
    let mut config = load_debug_sandbox_config(
        config_overrides
            .parse_overrides()
            .map_err(anyhow::Error::msg)?,
        codex_linux_sandbox_exe,
        config_options,
        /*strict_config*/ false,
    )
    .await?;

    // Session helpers and shared launches have independent policies and lifetimes.
    #[cfg(target_os = "linux")]
    let rules =
        if matches!(sandbox_type, SandboxType::Linux { .. }) && sandbox_state.is_none() && !piped {
            let rules = config.credential_file_rules()?;
            if !rules.is_empty()
                && credential_files::stderr_matches(rules.iter().map(|rule| rule.path.as_str()))?
            {
                // Returning an error would append a diagnostic to the credential.
                std::process::exit(1);
            }
            let mut paths = std::collections::BTreeSet::new();
            anyhow::ensure!(
                rules.iter().all(|rule| paths.insert(&rule.path)),
                "conflicting credential rules for the same file"
            );
            rules
        } else {
            Vec::new()
        };

    let statsig = if includes_managed_requirements
        && config.statsig_enabled()
        && config
            .config_layer_stack
            .ensure_config_server_applied()
            .is_ok()
    {
        EmbeddedNetworkPolicy::default().activate(&mut config);
        config
            .start_statsig(
                codex_core::statsig::StatsigSurface::Sandbox,
                codex_core::statsig::HostIdentity::LocalAccount,
            )
            .await
    } else {
        None
    };
    let cwd = &config.cwd;
    let env = create_env(
        &config.permissions.shell_environment_policy,
        /*thread_id*/ None,
    );
    let base_profile = match sandbox_state.as_ref() {
        Some(state) => match &state.permission_profile {
            PermissionProfile::External { .. } => {
                // `External` only says that the producer relies on an outer sandbox; it does not
                // include filesystem permissions we can recreate here. The consumer may not share
                // that sandbox, so use a locally enforceable read-only profile instead of spawning
                // without a sandbox.
                PermissionProfile::read_only()
            }
            permission_profile => permission_profile.clone(),
        },
        None => config.permissions.permission_profile().clone(),
    };
    if matches!(base_profile, PermissionProfile::Disabled) && sandbox_state_disable_network {
        anyhow::bail!(
            "--sandbox-state-disable-network cannot be applied to a disabled permission profile"
        );
    }
    let permission_profile = if !matches!(base_profile, PermissionProfile::Disabled)
        && (!sandbox_state_readable_root.is_empty() || sandbox_state_disable_network)
    {
        let file_system = base_profile
            .file_system_sandbox_policy()
            .with_additional_readable_roots(cwd, &sandbox_state_readable_root);
        let network = if sandbox_state_disable_network {
            NetworkSandboxPolicy::Restricted
        } else {
            base_profile.network_sandbox_policy()
        };
        PermissionProfile::from_runtime_permissions(&file_system, network)
    } else {
        base_profile
    };
    let use_legacy_landlock = sandbox_state.as_ref().map_or_else(
        || config.features.use_legacy_landlock(),
        |state| state.use_legacy_landlock,
    );
    // The parent can select MXC through a CLI override absent from the child's
    // disk config. Preserve that backend rather than weakening enforcement.
    // An explicit MXC launch fails closed if the native implementation is unavailable.
    let windows_sandbox_type = if sandbox_state.as_ref().is_some_and(|state| state.use_mxc) {
        WindowsMxc
    } else {
        config.effective_local_windows_sandbox_type()
    };

    let transparent_tcp = match sandbox_type {
        SandboxType::Linux { transparent_tcp } => {
            transparent_tcp
                || config
                    .permissions
                    .network
                    .as_ref()
                    .is_some_and(codex_core::config::NetworkProxySpec::transparent_tcp)
        }
        #[cfg(target_os = "macos")]
        SandboxType::Seatbelt => false,
        SandboxType::Windows => false,
    };
    let sandbox = match permission_profile.enforcement() {
        SandboxEnforcement::Disabled | SandboxEnforcement::External if transparent_tcp => {
            anyhow::bail!("--transparent-tcp requires a managed Linux sandbox");
        }
        SandboxEnforcement::Disabled | SandboxEnforcement::External => SandboxBackend::None,
        SandboxEnforcement::Managed => match sandbox_type {
            #[cfg(target_os = "macos")]
            SandboxType::Seatbelt => SandboxBackend::MacosSeatbelt,
            SandboxType::Linux { .. } => SandboxBackend::LinuxSeccomp,
            #[cfg(windows)]
            SandboxType::Windows if windows_sandbox_type == WindowsMxc => WindowsMxc,
            #[cfg(windows)]
            SandboxType::Windows => {
                let session_profile = if sandbox_state.is_none() {
                    config.permissions.effective_permission_profile()
                } else {
                    permission_profile
                };
                let workspace_roots = config
                    .effective_workspace_roots()
                    .iter()
                    .map(PathUri::to_abs_path)
                    .collect::<std::io::Result<Vec<_>>>()
                    .context("invalid Windows sandbox workspace roots")?;
                let exit_code = run_command_under_windows_session(
                    &config,
                    &session_profile,
                    command,
                    cwd.clone(),
                    workspace_roots,
                    env,
                )
                .await;
                codex_core::statsig::StatsigRuntime::finish(statsig).await;
                std::process::exit(exit_code);
            }
            #[cfg(not(windows))]
            SandboxType::Windows => anyhow::bail!("Windows sandbox is only available on Windows"),
        },
    };

    #[cfg(target_os = "macos")]
    let mut denial_logger = (log_denials && sandbox == SandboxBackend::MacosSeatbelt)
        .then(DenialLogger::new)
        .flatten();
    #[cfg(not(target_os = "macos"))]
    let _ = log_denials;

    // Keep the proxy alive until the child exits.
    let network_proxy = if sandbox != SandboxBackend::None
        && let Some(spec) = &config.permissions.network
    {
        Some(
            spec.start_proxy(
                codex_core::NetworkProxyHosting::Local,
                &permission_profile,
                managed_proxy_routing_for_windows_sandbox(windows_sandbox_type),
                local_binding_policy_for_sandbox(windows_sandbox_type, Some(std::env::consts::OS)),
                /*policy_decider*/ None,
                /*blocked_request_observer*/ None,
                config.managed_network_requirements_enabled(),
                NetworkProxyAuditMetadata::default(),
            )
            .await
            .map_err(|err| anyhow::anyhow!("failed to start managed network proxy: {err}"))?,
        )
    } else {
        None
    };
    let network = network_proxy
        .as_ref()
        .map(codex_core::config::StartedNetworkProxy::proxy);
    #[cfg(target_os = "linux")]
    let credential_proxy = if rules.is_empty() {
        None
    } else {
        anyhow::ensure!(
            includes_managed_requirements,
            "use --include-managed-config with --permission-profile to check credential file policy"
        );
        anyhow::ensure!(
            sandbox == SandboxBackend::LinuxSeccomp
                && permission_profile.network_sandbox_policy().is_enabled()
                && !use_legacy_landlock
                && !transparent_tcp,
            "credential files require bubblewrap with an explicit managed network proxy"
        );
        let proxy = network
            .as_ref()
            .context("credential files require a managed network proxy")?;
        Some(proxy.for_execution(
            codex_exec_server::LOCAL_ENVIRONMENT_ID,
            "sandbox",
            uuid::Uuid::new_v4().to_string(),
            /*environment_policy*/ None,
            /*fallback_policy_decider*/ None,
        )?)
    };
    let network = network.as_ref();
    #[cfg(target_os = "linux")]
    let network = credential_proxy.as_ref().or(network);
    let sandbox_exe = match sandbox {
        SandboxBackend::LinuxSeccomp => config.codex_linux_sandbox_exe.clone(),
        WindowsMxc => Some(std::env::current_exe()?),
        SandboxBackend::None
        | SandboxBackend::MacosSeatbelt
        | SandboxBackend::WindowsRestrictedToken => None,
    };
    let mut command = command.into_iter();
    let program = command
        .next()
        .context("sandbox command must not be empty")?;
    let cwd = PathUri::from_abs_path(cwd);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let manager = SandboxManager::for_inherited_terminal(allow_unix_sockets);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let manager = SandboxManager::new();
    if transparent_tcp && network.is_none() {
        anyhow::bail!("--transparent-tcp requires a managed network proxy");
    }
    let manager = manager.with_linux_sandbox_transparent_tcp(transparent_tcp);
    let workspace_roots = sandbox_state.is_none().then(|| {
        config
            .permissions
            .workspace_roots()
            .iter()
            .map(PathUri::from_abs_path)
            .collect::<Vec<_>>()
    });
    #[cfg(target_os = "macos")]
    let env = {
        let mut env_map = env;
        if sandbox == SandboxBackend::MacosSeatbelt {
            env_map.insert(CODEX_SANDBOX_ENV_VAR.to_string(), "seatbelt".to_string());
        }
        env_map
    };
    let wrapped = manager.transform(SandboxTransformRequest {
        command: SandboxCommand {
            program: program.into(),
            args: command.collect(),
            cwd: cwd.clone(),
            env,
            managed_network: None,
            additional_permissions: None,
        },
        permissions: &permission_profile,
        workspace_roots: workspace_roots.as_deref(),
        selection: SandboxSelection::Explicit(sandbox),
        network: SandboxNetwork::new(network.is_some(), network, /*environment_id*/ None),
        sandbox_policy_cwd: &cwd,
        executables: SandboxExecutables::Launcher(sandbox_exe.as_deref()),
        use_legacy_landlock,
        windows_sandbox_level: WindowsSandboxLevel::Disabled,
    })?;

    #[cfg(target_os = "linux")]
    let (command, credential_launch) = if rules.is_empty() {
        (wrapped.into_direct_command()?, None)
    } else {
        let files = rules.iter().map(|rule| credential_files::CredentialFile {
            path: &rule.path,
            extraction: rule.extract.as_deref().map_or(
                CredentialFileExtraction::WholeFile,
                CredentialFileExtraction::CaptureGroup1,
            ),
            url_prefixes: &rule.url_prefixes,
        });
        let (command, launch) = credential_files::prepare(wrapped, files)
            .await?
            .unwrap_or_else(|| std::process::exit(1));
        (command, Some(launch))
    };
    #[cfg(not(target_os = "linux"))]
    let command = wrapped.into_direct_command()?;
    let child =
        spawn_debug_sandbox_child(command, permission_profile.network_sandbox_policy(), piped)
            .await?;

    #[cfg(target_os = "macos")]
    if let Some(denial_logger) = &mut denial_logger {
        denial_logger.on_child_spawn(&child);
    }

    Ok(StartedSandboxChild {
        child,
        #[cfg(target_os = "linux")]
        credential_launch,
        _network_proxy: network_proxy,
        statsig,
        #[cfg(target_os = "macos")]
        denial_logger,
    })
}

#[cfg(target_os = "windows")]
async fn run_command_under_windows_session(
    config: &Config,
    permission_profile: &PermissionProfile,
    command: Vec<String>,
    cwd: AbsolutePathBuf,
    workspace_roots: Vec<AbsolutePathBuf>,
    env: std::collections::HashMap<String, String>,
) -> i32 {
    use codex_core::windows_sandbox::WindowsSandboxLevelExt;
    use codex_protocol::config_types::WindowsSandboxLevel;
    use codex_windows_sandbox::WindowsSandboxProxySettingsMode;
    use codex_windows_sandbox::WindowsSandboxSessionRequest;
    use codex_windows_sandbox::resolve_windows_deny_read_paths;
    use codex_windows_sandbox::spawn_windows_sandbox_session_for_level;

    // Setup reconciles persistent deny ACLs against this list. An empty list
    // would discard the profile's denies, including on subsequent launches.
    let (mut file_system, _) = permission_profile.to_runtime_permissions();
    file_system.remove_skip_missing_path_entries();
    let file_system = file_system.materialize_project_roots_with_workspace_roots(&workspace_roots);
    let deny_read_paths = match resolve_windows_deny_read_paths(&file_system, &cwd) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("windows sandbox failed: {err}");
            return 1;
        }
    };

    let empty_paths: &[AbsolutePathBuf] = &[];
    let spawned = spawn_windows_sandbox_session_for_level(WindowsSandboxSessionRequest {
        permission_profile,
        workspace_roots: workspace_roots.as_slice(),
        codex_home: config.codex_home.as_path(),
        command,
        cwd: cwd.as_path(),
        env_map: env,
        windows_sandbox_level: WindowsSandboxLevel::from_config(config),
        proxy_settings_mode: WindowsSandboxProxySettingsMode::Preserve,
        proxy_enforced: false,
        network_proxy_restricting_sid: None,
        timeout_ms: None,
        read_roots_override: None,
        read_roots_include_platform_defaults: false,
        write_roots_override: None,
        deny_read_paths_override: &deny_read_paths,
        deny_write_paths_override: empty_paths,
        tty: false,
        stdin_open: true,
    })
    .await;

    let spawned = match spawned {
        Ok(spawned) => spawned,
        Err(err) => {
            eprintln!("windows sandbox failed: {err}");
            return 1;
        }
    };

    codex_windows_sandbox::forward_sandbox_session_stdio(spawned).await
}

async fn spawn_debug_sandbox_child(
    command: std::process::Command,
    network_sandbox_policy: NetworkSandboxPolicy,
    piped: bool,
) -> std::io::Result<Child> {
    let mut cmd = TokioCommand::from(command);
    if !network_sandbox_policy.is_enabled() {
        cmd.env(CODEX_SANDBOX_NETWORK_DISABLED_ENV_VAR, "1");
    }

    if piped {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    cmd.kill_on_drop(true).spawn()
}

async fn load_debug_sandbox_config(
    cli_overrides: Vec<(String, TomlValue)>,
    codex_linux_sandbox_exe: Option<PathBuf>,
    options: DebugSandboxConfigOptions,
    strict_config: bool,
) -> anyhow::Result<Config> {
    let cloud_config_bundle = cloud_config::bootstrap_cloud_config_bundle(
        &cli_overrides,
        &options,
        find_codex_home,
        strict_config,
    )
    .await?;

    load_debug_sandbox_config_with_codex_home(
        cli_overrides,
        codex_linux_sandbox_exe,
        options,
        /*codex_home*/ None,
        cloud_config_bundle,
        strict_config,
    )
    .await
}

async fn load_debug_sandbox_config_with_codex_home(
    cli_overrides: Vec<(String, TomlValue)>,
    codex_linux_sandbox_exe: Option<PathBuf>,
    options: DebugSandboxConfigOptions,
    codex_home: Option<PathBuf>,
    cloud_config_bundle: CloudConfigBundleLoader,
    strict_config: bool,
) -> anyhow::Result<Config> {
    let DebugSandboxConfigOptions {
        sandbox_state: _,
        permissions_profile,
        cwd,
        managed_requirements_mode,
        loader_overrides,
    } = options;
    let mut cli_overrides = cli_overrides;

    if let Some(permissions_profile) = permissions_profile {
        cli_overrides.push((
            "default_permissions".to_string(),
            TomlValue::String(permissions_profile),
        ));
    }

    // For legacy configs, `codex sandbox` historically defaulted to read-only
    // instead of inheriting ambient `sandbox_mode` settings from user/system
    // config. Keep that behavior unless this invocation explicitly passes a
    // legacy `sandbox_mode` CLI override for compatibility with older callers.
    let uses_legacy_sandbox_mode_override = cli_overrides_use_legacy_sandbox_mode(&cli_overrides);
    let config = build_debug_sandbox_config_with_loader_overrides(
        cli_overrides.clone(),
        ConfigOverrides {
            cwd: cwd.clone(),
            codex_linux_sandbox_exe: codex_linux_sandbox_exe.clone(),
            ..Default::default()
        },
        codex_home.clone(),
        managed_requirements_mode,
        loader_overrides.clone(),
        cloud_config_bundle.clone(),
        strict_config,
    )
    .await?;

    if config_uses_permission_profiles(&config) || uses_legacy_sandbox_mode_override {
        return Ok(config);
    }

    build_debug_sandbox_config_with_loader_overrides(
        cli_overrides,
        ConfigOverrides {
            sandbox_mode: Some(SandboxMode::ReadOnly),
            cwd,
            codex_linux_sandbox_exe,
            ..Default::default()
        },
        codex_home,
        managed_requirements_mode,
        loader_overrides,
        cloud_config_bundle,
        strict_config,
    )
    .await
    .map_err(Into::into)
}

async fn build_debug_sandbox_config_with_loader_overrides(
    cli_overrides: Vec<(String, TomlValue)>,
    harness_overrides: ConfigOverrides,
    codex_home: Option<PathBuf>,
    managed_requirements_mode: ManagedRequirementsMode,
    mut loader_overrides: LoaderOverrides,
    cloud_config_bundle: CloudConfigBundleLoader,
    strict_config: bool,
) -> std::io::Result<Config> {
    let mut builder = ConfigBuilder::default()
        .cli_overrides(cli_overrides)
        .harness_overrides(harness_overrides)
        .cloud_config_bundle(cloud_config_bundle)
        .strict_config(strict_config);
    if matches!(managed_requirements_mode, ManagedRequirementsMode::Ignore) {
        loader_overrides.ignore_managed_requirements = true;
    }
    builder = builder.loader_overrides(loader_overrides);
    if let Some(codex_home) = codex_home {
        builder = builder
            .codex_home(codex_home.clone())
            .fallback_cwd(Some(codex_home));
    }
    let config = builder.build().await?;
    config.validate_windows_mxc_requirement()?;
    Ok(config)
}

fn config_uses_permission_profiles(config: &Config) -> bool {
    config
        .config_layer_stack
        .effective_config()
        .get("default_permissions")
        .is_some()
}

fn cli_overrides_use_legacy_sandbox_mode(cli_overrides: &[(String, TomlValue)]) -> bool {
    cli_overrides.iter().any(|(key, _)| key == "sandbox_mode")
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_config::ConfigRequirementsToml;
    use codex_config::test_support::CloudConfigBundleFixture;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    const CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS: &str = r#"
default_permissions = "managed-cloud"

[allowed_permission_profiles]
managed-cloud = true

[permissions.managed-cloud]
extends = ":workspace"

[permissions.managed-cloud.network]
enabled = true
"#;

    async fn build_debug_sandbox_config(
        cli_overrides: Vec<(String, TomlValue)>,
        harness_overrides: ConfigOverrides,
        codex_home: Option<PathBuf>,
        managed_requirements_mode: ManagedRequirementsMode,
        strict_config: bool,
    ) -> std::io::Result<Config> {
        build_debug_sandbox_config_with_loader_overrides(
            cli_overrides,
            harness_overrides,
            codex_home,
            managed_requirements_mode,
            LoaderOverrides::default(),
            CloudConfigBundleLoader::default(),
            strict_config,
        )
        .await
    }

    fn escape_toml_path(path: &std::path::Path) -> String {
        path.display().to_string().replace('\\', "\\\\")
    }

    fn write_permissions_profile_config(
        codex_home: &TempDir,
        docs: &std::path::Path,
        private: &std::path::Path,
    ) -> std::io::Result<()> {
        write_permissions_profile_config_to_path(
            &codex_home.path().join("config.toml"),
            docs,
            private,
        )
    }

    fn write_permissions_profile_config_to_path(
        config_path: &std::path::Path,
        docs: &std::path::Path,
        private: &std::path::Path,
    ) -> std::io::Result<()> {
        std::fs::create_dir_all(private)?;
        let config = format!(
            "default_permissions = \"limited-read-test\"\n\
             [permissions.limited-read-test.filesystem]\n\
             \":minimal\" = \"read\"\n\
             \"{}\" = \"read\"\n\
             \"{}\" = \"none\"\n\
             \n\
             [permissions.limited-read-test.network]\n\
             enabled = true\n",
            escape_toml_path(docs),
            escape_toml_path(private),
        );
        std::fs::write(config_path, config)?;
        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_honors_active_permission_profiles() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;
        let sandbox_paths = TempDir::new()?;
        let docs = sandbox_paths.path().join("docs");
        let private = docs.join("private");
        write_permissions_profile_config(&codex_home, &docs, &private)?;
        let codex_home_path = codex_home.path().to_path_buf();

        let profile_config = build_debug_sandbox_config(
            Vec::new(),
            ConfigOverrides::default(),
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;
        let legacy_config = build_debug_sandbox_config(
            Vec::new(),
            ConfigOverrides {
                sandbox_mode: Some(SandboxMode::ReadOnly),
                ..Default::default()
            },
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: None,
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Include,
                loader_overrides: LoaderOverrides::default(),
            },
            Some(codex_home_path),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        assert!(config_uses_permission_profiles(&config));
        assert!(
            profile_config.permissions.file_system_sandbox_policy()
                != legacy_config.permissions.file_system_sandbox_policy(),
            "test fixture should distinguish profile syntax from legacy sandbox_mode"
        );
        assert_eq!(
            config.permissions.file_system_sandbox_policy(),
            profile_config.permissions.file_system_sandbox_policy(),
        );
        assert_ne!(
            config.permissions.file_system_sandbox_policy(),
            legacy_config.permissions.file_system_sandbox_policy(),
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_honors_config_profile_loader_overrides() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;
        let sandbox_paths = TempDir::new()?;
        let docs = sandbox_paths.path().join("docs");
        let private = docs.join("private");
        let profile_path = codex_home.path().join("work.config.toml");
        write_permissions_profile_config_to_path(&profile_path, &docs, &private)?;
        let codex_home_path = codex_home.path().to_path_buf();
        let loader_overrides = LoaderOverrides {
            user_config_path: Some(AbsolutePathBuf::from_absolute_path(&profile_path)?),
            user_config_profile: Some("work".parse().expect("profile name should parse")),
            ..LoaderOverrides::default()
        };

        let profile_config = build_debug_sandbox_config_with_loader_overrides(
            Vec::new(),
            ConfigOverrides::default(),
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            loader_overrides.clone(),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;
        let read_only_config = build_debug_sandbox_config(
            Vec::new(),
            ConfigOverrides {
                sandbox_mode: Some(SandboxMode::ReadOnly),
                ..Default::default()
            },
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: None,
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Include,
                loader_overrides,
            },
            Some(codex_home_path),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        assert!(config_uses_permission_profiles(&config));
        assert_ne!(
            profile_config.permissions.file_system_sandbox_policy(),
            read_only_config.permissions.file_system_sandbox_policy(),
            "test fixture should distinguish the profile config from read-only"
        );
        assert_eq!(
            config.permissions.file_system_sandbox_policy(),
            profile_config.permissions.file_system_sandbox_policy(),
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_honors_explicit_legacy_sandbox_mode() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;
        let codex_home_path = codex_home.path().to_path_buf();
        let cli_overrides = vec![(
            "sandbox_mode".to_string(),
            TomlValue::String("workspace-write".to_string()),
        )];

        let workspace_write_config = build_debug_sandbox_config(
            cli_overrides.clone(),
            ConfigOverrides::default(),
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;
        let read_only_config = build_debug_sandbox_config(
            Vec::new(),
            ConfigOverrides {
                sandbox_mode: Some(SandboxMode::ReadOnly),
                ..Default::default()
            },
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;

        let config = load_debug_sandbox_config_with_codex_home(
            cli_overrides,
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: None,
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Include,
                loader_overrides: LoaderOverrides::default(),
            },
            Some(codex_home_path),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        if cfg!(target_os = "windows") {
            assert_eq!(
                workspace_write_config
                    .permissions
                    .file_system_sandbox_policy(),
                read_only_config.permissions.file_system_sandbox_policy(),
                "workspace-write downgrades to read-only when the Windows sandbox is disabled"
            );
        } else {
            assert_ne!(
                workspace_write_config
                    .permissions
                    .file_system_sandbox_policy(),
                read_only_config.permissions.file_system_sandbox_policy(),
                "test fixture should distinguish explicit workspace-write from read-only"
            );
        }
        assert_eq!(
            config.permissions.file_system_sandbox_policy(),
            workspace_write_config
                .permissions
                .file_system_sandbox_policy(),
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_defaults_legacy_configs_to_read_only() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;
        let codex_home_path = codex_home.path().to_path_buf();

        let read_only_config = build_debug_sandbox_config(
            Vec::new(),
            ConfigOverrides {
                sandbox_mode: Some(SandboxMode::ReadOnly),
                ..Default::default()
            },
            Some(codex_home_path.clone()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: None,
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Include,
                loader_overrides: LoaderOverrides::default(),
            },
            Some(codex_home_path),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        assert!(!config_uses_permission_profiles(&config));
        assert_eq!(
            config.permissions.file_system_sandbox_policy(),
            read_only_config.permissions.file_system_sandbox_policy(),
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_honors_explicit_builtin_permission_profile() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: Some(":workspace".to_string()),
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Ignore,
                loader_overrides: LoaderOverrides::default(),
            },
            Some(codex_home.path().to_path_buf()),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        let actual = config
            .permissions
            .permission_profile()
            .file_system_sandbox_policy();
        let expected = codex_protocol::models::PermissionProfile::workspace_write()
            .file_system_sandbox_policy();
        assert!(
            expected
                .entries
                .iter()
                .all(|entry| actual.entries.contains(entry)),
            "explicit workspace profile should preserve the built-in workspace rules"
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_honors_explicit_cloud_managed_permission_profile() -> anyhow::Result<()>
    {
        let codex_home = TempDir::new()?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: Some("managed-cloud".to_string()),
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Include,
                loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            },
            Some(codex_home.path().to_path_buf()),
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS,
            ),
            /*strict_config*/ false,
        )
        .await?;

        assert_eq!(
            config
                .permissions
                .active_permission_profile()
                .map(|profile| profile.id),
            Some("managed-cloud".to_string()),
        );
        assert_eq!(
            config.permissions.network_sandbox_policy(),
            NetworkSandboxPolicy::Enabled,
        );
        assert_eq!(
            config.config_layer_stack.requirements_toml(),
            &toml::from_str::<ConfigRequirementsToml>(
                CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS,
            )?,
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_ignores_cloud_managed_permission_profiles_by_default()
    -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: Some(":workspace".to_string()),
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Ignore,
                loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
            },
            Some(codex_home.path().to_path_buf()),
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                CLOUD_MANAGED_PERMISSION_PROFILE_REQUIREMENTS,
            ),
            /*strict_config*/ false,
        )
        .await?;

        assert_eq!(
            config
                .permissions
                .active_permission_profile()
                .map(|profile| profile.id),
            Some(":workspace".to_string()),
        );
        assert_eq!(
            config.permissions.network_sandbox_policy(),
            NetworkSandboxPolicy::Restricted,
        );
        assert_eq!(
            config.config_layer_stack.requirements_toml(),
            &ConfigRequirementsToml::default(),
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_honors_explicit_named_permission_profile() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;
        let sandbox_paths = TempDir::new()?;
        let docs = sandbox_paths.path().join("docs");
        let private = docs.join("private");
        write_permissions_profile_config(&codex_home, &docs, &private)?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: Some("limited-read-test".to_string()),
                cwd: None,
                managed_requirements_mode: ManagedRequirementsMode::Ignore,
                loader_overrides: LoaderOverrides::default(),
            },
            Some(codex_home.path().to_path_buf()),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        let expected = build_debug_sandbox_config(
            vec![(
                "default_permissions".to_string(),
                TomlValue::String("limited-read-test".to_string()),
            )],
            ConfigOverrides::default(),
            Some(codex_home.path().to_path_buf()),
            ManagedRequirementsMode::Include,
            /*strict_config*/ false,
        )
        .await?;

        assert_eq!(
            config.permissions.file_system_sandbox_policy(),
            expected.permissions.file_system_sandbox_policy()
        );

        Ok(())
    }

    #[tokio::test]
    async fn debug_sandbox_uses_explicit_cwd() -> anyhow::Result<()> {
        let codex_home = TempDir::new()?;
        let cwd = TempDir::new()?;

        let config = load_debug_sandbox_config_with_codex_home(
            Vec::new(),
            /*codex_linux_sandbox_exe*/ None,
            DebugSandboxConfigOptions {
                sandbox_state: Default::default(),
                permissions_profile: Some(":workspace".to_string()),
                cwd: Some(cwd.path().to_path_buf()),
                managed_requirements_mode: ManagedRequirementsMode::Ignore,
                loader_overrides: LoaderOverrides::default(),
            },
            Some(codex_home.path().to_path_buf()),
            CloudConfigBundleLoader::default(),
            /*strict_config*/ false,
        )
        .await?;

        assert_eq!(config.cwd.as_path(), cwd.path());

        Ok(())
    }
}
