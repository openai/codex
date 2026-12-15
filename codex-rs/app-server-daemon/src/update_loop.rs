//! Owns scheduled and manual installs, daemon restarts, and updater replacement.

use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
#[cfg(unix)]
use std::process::Command as StdCommand;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use futures::FutureExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
#[cfg(unix)]
use tokio::signal::unix::Signal;
#[cfg(unix)]
use tokio::signal::unix::SignalKind;
#[cfg(unix)]
use tokio::signal::unix::signal;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::sleep_until;

use crate::Daemon;
use crate::RestartIfRunningOutcome;
use crate::RestartMode;
use crate::managed_install::ExecutableIdentity;
use crate::managed_install::executable_identity;
use crate::managed_install::resolved_managed_codex_bin;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::settings::DaemonSettings;
use crate::settings::UpdaterSettings;

#[path = "manual_update.rs"]
mod manual_update;
#[path = "migration.rs"]
mod migration;

/// A managed stable installation eligible for an update alongside the CLI.
pub struct CliUpdate(Daemon);

impl CliUpdate {
    pub async fn pending() -> Result<Option<Self>> {
        let daemon = Daemon::from_environment();
        if let Err(err) = &daemon
            && let Some(io) = err.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::NotFound
        {
            return Ok(None);
        }
        let daemon = daemon?;
        if !Self::allowed(&daemon).await? {
            return Ok(None);
        }
        crate::ensure_supported_platform()?;
        #[cfg(windows)]
        if crate::backend::windows::is_elevated()? {
            eprintln!(
                "Skipping the background server update. Run it from a non-elevated terminal."
            );
            return Ok(None);
        }
        Ok(Some(Self(daemon)))
    }

    async fn allowed(daemon: &Daemon) -> Result<bool> {
        let reason = if !daemon.is_stable_standalone_release()? {
            if !manual_update::is_managed_release(daemon)? {
                return Ok(false);
            }
            "the installed version is pinned or outside the stable channel"
        } else if !daemon.load_settings().await?.auto_update_enabled {
            "automatic updates are disabled"
        } else if !crate::update_policy::allowed(daemon).await? {
            "managed policy disables updates"
        } else {
            return Ok(true);
        };
        daemon.diagnostic(format_args!(
            "Skipping the background server update because {reason}."
        ));
        Ok(false)
    }

    pub async fn run(self, factory: HttpClientFactory) -> Result<Option<crate::UpdateOutput>> {
        let http =
            RouteAwareClientPool::new_without_request_logging(factory, ClientRouteClass::Other);
        match self.run_with_http(&http).await {
            Err(err) if err.is::<CliUpdateSkipped>() => Ok(None),
            result => result.map(Some),
        }
    }

    async fn run_with_http(&self, http: &impl InstallerHttp) -> Result<crate::UpdateOutput> {
        let daemon = &self.0;
        if daemon.pid_file.ends_with(crate::LEGACY_PID_FILE_NAME) {
            return migration::run(http, daemon, UpdateTrigger::Cli).await;
        }
        // The manual update socket can restore pins. Run the same installer locally.
        {
            let _lock = daemon.acquire_operation_lock().await?;
            anyhow::ensure!(
                daemon.current_installation()?.pid_file == daemon.pid_file,
                "daemon installation changed during the update"
            );
            ensure_allowed(daemon, UpdateTrigger::Cli).await?;
        }
        manual_update::run(http, daemon, foreground_cancellation()?, UpdateTrigger::Cli).await
    }
}

pub(crate) async fn request_manual_update(
    daemon: &Daemon,
    http_client_factory: HttpClientFactory,
) -> Result<crate::UpdateOutput> {
    if daemon
        .pid_file
        .file_name()
        .is_some_and(|name| name == crate::LEGACY_PID_FILE_NAME)
        && manual_update::supported(daemon)?
    {
        let http = RouteAwareClientPool::new_without_request_logging(
            http_client_factory,
            ClientRouteClass::Other,
        );
        return migration::run(&http, daemon, UpdateTrigger::Manual).await;
    }
    manual_update::request(daemon).await
}

// Same frame length as "update\n". Older workers discard unknown requests.
const CHECK_REQUEST: &[u8; 7] = b"check?\n";

/// Ensure the managed updater is running and ask it to advance its first scheduled check.
/// Shutdown cancels waits but lets an in-progress launch finish publishing its PID.
pub async fn request_background_update_check(shutdown: impl Future<Output = ()>) -> Result<()> {
    request_background_update_check_for(&Daemon::from_environment()?, shutdown).await
}

async fn request_background_update_check_for(
    daemon: &Daemon,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    let mut launched_updater = false;
    let mut delay = crate::START_POLL_INTERVAL;
    let mut deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let lock = tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            _ = sleep_until(deadline) => return Ok(()),
            lock = daemon.acquire_operation_lock() => lock?,
        };
        let selected = daemon.current_installation()?;
        let settings = selected.load_settings().await?;
        if !settings.auto_update_enabled
            || !selected.is_stable_standalone_release()?
            || selected.running_backend(&settings).await?.is_none()
        {
            return Ok(());
        }
        // Leave an existing worker (including a one-shot manual update) alone.
        // Never cancel a launch during stale PID cleanup, publication or Windows readiness.
        // A worker can exit before binding. Retry liveness checks, but launch at most once.
        if !launched_updater
            && !crate::backend::pid_update_loop_backend(selected.backend_paths(&settings))
                .is_starting_or_running()
                .await?
        {
            if shutdown.as_mut().now_or_never().is_some()
                || !selected.ensure_managed_updater(&settings).await?
            {
                return Ok(());
            }
            launched_updater = true;
            // Unix workers verify their executable before binding the listener.
            deadline = Instant::now() + Duration::from_secs(30);
        }
        let socket = selected.manual_update_socket_path();
        let send = async {
            let mut connection = codex_uds::UnixStream::connect(&socket).await?;
            #[cfg(windows)]
            connection.ensure_non_elevated_peer()?;
            connection.write_all(CHECK_REQUEST).await
        };
        let result = tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            _ = sleep_until(deadline) => return Ok(()),
            result = send => result,
        };
        match result {
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                drop(lock);
                tokio::select! {
                    _ = &mut shutdown => return Ok(()),
                    _ = sleep(delay) => {}
                }
                delay = (delay * 2).min(Duration::from_secs(1));
            }
            result => return result.map_err(Into::into),
        }
    }
}

const INITIAL_UPDATE_DELAY: Duration = Duration::from_secs(5 * 60);
const RESTART_RETRY_INTERVAL: Duration = Duration::from_millis(50);
// Manual update responses are capped after JSON serialization. This leaves room for the status,
// envelope, and the worst-case six-byte JSON escape for every captured byte.
const INSTALLER_STDERR_TAIL_BYTES: usize = 2 * 1024;
const INSTALLER_STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(unix)]
const INSTALL_URL: &str = "https://chatgpt.com/codex/install.sh";
#[cfg(windows)]
const INSTALL_URL: &str = "https://chatgpt.com/codex/install.ps1";

pub(crate) async fn run(
    http_client_factory: HttpClientFactory,
    restore_release: Option<String>,
) -> Result<()> {
    let daemon = Daemon::from_environment()?;
    crate::backend::stderr_log::start(daemon.update_pid_file.with_extension("stderr.log"));
    let http = RouteAwareClientPool::new_without_request_logging(
        http_client_factory,
        ClientRouteClass::Other,
    );
    run_with_http(
        &http,
        &daemon,
        &current_updater_identity().await?,
        restore_release,
    )
    .await
}

async fn run_with_http(
    http: &impl InstallerHttp,
    daemon: &Daemon,
    running_updater_identity: &ExecutableIdentity,
    mut restore_release: Option<String>,
) -> Result<()> {
    #[cfg(unix)]
    let mut terminate =
        signal(SignalKind::terminate()).context("failed to install updater shutdown handler")?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let paths = daemon.backend_paths(&DaemonSettings::default());
        for backend in [
            crate::backend::pid_backend(paths.clone()),
            crate::backend::pid_update_loop_backend(paths),
        ] {
            // Inspection failures must preserve legacy records without blocking updates.
            let _ = backend.promote_legacy_identity().await;
        }
    }
    #[cfg(windows)]
    let updater = {
        // Updater ownership needs only paths, not settings that may be mid-edit.
        crate::backend::pid_update_loop_backend(daemon.backend_paths(&DaemonSettings::default()))
    };
    #[cfg(windows)]
    updater.wait_for_ownership().await?;
    #[cfg(windows)]
    let mut terminate = Signal;
    #[cfg(windows)]
    let _installer_job = crate::backend::windows::updater_job()?;
    let socket_path = daemon.manual_update_socket_path();
    codex_uds::prepare_private_socket_directory(
        socket_path
            .parent()
            .context("updater socket has no parent")?,
    )
    .await?;
    #[cfg(unix)]
    let (listener, _socket_guard) =
        codex_app_server_transport::bind_private_daemon_socket(&socket_path).await?;
    #[cfg(windows)]
    let listener = {
        if socket_path.exists() {
            tokio::fs::remove_file(&socket_path).await?;
        }
        codex_uds::UnixListener::bind(&socket_path).await?
    };
    let mut listener = Some(listener);
    #[cfg(windows)]
    updater.mark_ready().await?;
    let needs_managed_handoff =
        match resolved_managed_codex_bin(&daemon.current_managed_codex_bin()?).await {
            Ok(managed_bin) => executable_identity(&managed_bin)
                .await
                .map_or(true, |identity| identity != *running_updater_identity),
            Err(_) => true,
        };
    let auto_update_enabled = UpdaterSettings::load(&daemon.settings_file)
        .await
        .map(|settings| settings.auto_update_enabled)
        .unwrap_or(true);
    let mut initial_delay =
        restore_release.is_none() && !needs_managed_handoff && auto_update_enabled;
    let mut next_check = Instant::now()
        + if initial_delay {
            INITIAL_UPDATE_DELAY
        } else {
            Duration::from_secs(15)
        };
    let mut manual_handoff_pending = needs_managed_handoff;
    loop {
        tokio::select! {
            biased;
            _ = terminate.recv() => return Ok(()),
            connection = listener.as_mut().context("updater listener closed")?.accept() => {
                let connection = connection.context("failed to accept updater request")?;
                // Only a manual CLI launch under the operation lock supplies this
                // single-use authority. Ordinary socket requests cannot undo a pin.
                let disposition = match manual_update::handle_request(connection, http, daemon, &mut terminate, &mut restore_release).await {
                    Ok(manual_update::RequestDisposition::Check) => {
                        if initial_delay {
                            next_check = Instant::now();
                        }
                        continue;
                    }
                    Ok(manual_update::RequestDisposition::Stop) => return Ok(()),
                    Ok(disposition) => disposition,
                    Err(_) => manual_update::RequestDisposition::Continue,
                };
                if UpdaterSettings::load(&daemon.settings_file)
                    .await
                    .is_ok_and(|settings| !settings.auto_update_enabled)
                {
                    // Drain requests queued during this one-shot update before exiting.
                    next_check = Instant::now() + Duration::from_millis(100);
                    continue;
                }
                if matches!(disposition, manual_update::RequestDisposition::Unchanged) {
                    continue;
                }
                initial_delay = false;
                manual_handoff_pending = true;
                next_check = Instant::now();
            }
            _ = sleep_until(next_check) => {
                // The authorizing CLI may have exited before sending its request.
                if restore_release.is_some() {
                    return Ok(());
                }
                // Later launches must respect both the configured interval and retry backoff.
                initial_delay = false;
                match crate::update_policy::allowed(daemon).await {
                    Ok(false) => return Ok(()),
                    Err(_) => {
                        daemon.diagnostic(format_args!("warning: daemon update policy is unavailable; retrying"));
                        next_check = Instant::now() + Duration::from_secs(60);
                        continue;
                    }
                    Ok(true) => {}
                }
                match UpdaterSettings::load(&daemon.settings_file).await {
                    Ok(settings) if !settings.auto_update_enabled => return Ok(()),
                    Err(_) => {
                        next_check = Instant::now() + Duration::from_secs(60);
                        continue;
                    }
                    Ok(_) => {}
                }
                // Failed successor cleanup leaves its PID published. The predecessor
                // must stop instead of installing again without ownership.
                #[cfg(windows)]
                updater.wait_for_ownership().await?;
                if manual_handoff_pending {
                    if !daemon.is_stable_standalone_release()? {
                        if !daemon.has_latest_selection_marker() {
                            return Ok(());
                        }
                        next_check = Instant::now() + Duration::from_secs(30);
                        continue;
                    }
                    match adopt_managed_updater(daemon, running_updater_identity, &mut listener).await {
                        Ok(UpdateLoopControl::Stop) => return Ok(()),
                        Ok(UpdateLoopControl::Continue) => {
                            manual_handoff_pending = false;
                            let Some(delay) = next_update_delay(daemon).await else {
                                return Ok(());
                            };
                            next_check = Instant::now() + delay;
                        }
                        Err(err) => {
                            if listener.is_none() {
                                return Err(err);
                            }
                            let _ = crate::stderr_writer().write_all(format!("warning: failed to refresh managed updater: {err:#}\n").as_bytes());
                            next_check = Instant::now() + Duration::from_secs(30);
                        }
                    }
                    continue;
                }
                let started = std::time::Instant::now();
                match update_once(http, daemon, running_updater_identity, terminate.recv(), UpdateTrigger::Scheduled).await {
                    Ok((UpdateLoopControl::Continue, Some(_))) => {
                        manual_handoff_pending = true;
                        next_check = Instant::now();
                        continue;
                    }
                    Ok((UpdateLoopControl::Continue, None)) => {}
                    Err(err) => {
                        let _ = crate::diagnostics::result::<()>("scheduled_update", started, Err(err));
                    }
                    Ok((UpdateLoopControl::Stop, _)) => return Ok(()),
                }
                let Some(delay) = next_update_delay(daemon).await else {
                    return Ok(());
                };
                next_check = Instant::now() + delay;
            }
        }
    }
}

async fn next_update_delay(daemon: &Daemon) -> Option<Duration> {
    match UpdaterSettings::load(&daemon.settings_file).await {
        Ok(settings) if !settings.auto_update_enabled => None,
        Ok(settings) => Some(settings.update_interval(Duration::from_secs(60))),
        Err(_) => Some(Duration::from_secs(60)),
    }
}

async fn adopt_managed_updater(
    daemon: &Daemon,
    running_identity: &ExecutableIdentity,
    listener: &mut Option<codex_uds::UnixListener>,
) -> Result<UpdateLoopControl> {
    let managed_bin = resolved_managed_codex_bin(&daemon.current_managed_codex_bin()?).await?;
    if executable_identity(&managed_bin).await? == *running_identity {
        return Ok(UpdateLoopControl::Continue);
    }
    if !crate::managed_install::supports_daemon_update_loop(&managed_bin).await {
        return Ok(UpdateLoopControl::Stop);
    }
    #[cfg(unix)]
    {
        let _ = listener;
        reexec_managed_updater(
            &managed_bin,
            daemon
                .update_pid_file
                .parent()
                .context("updater pid path has no parent")?,
        )
        .map(|_| UpdateLoopControl::Stop)
    }
    #[cfg(windows)]
    {
        let replacement = crate::backend::pid_update_loop_backend(
            daemon.backend_paths_with_bin(&daemon.load_settings().await?, &managed_bin),
        );
        listener.take();
        if let Err(err) = replacement.replace_current_updater().await {
            // A failed replacement may still own the PID if its cleanup could
            // not terminate the successor. Never reopen our request socket then.
            replacement.wait_for_ownership().await?;
            let socket_path = daemon.manual_update_socket_path();
            if socket_path.exists() {
                tokio::fs::remove_file(&socket_path).await?;
            }
            *listener = Some(codex_uds::UnixListener::bind(&socket_path).await?);
            return Err(err);
        }
        Ok(UpdateLoopControl::Stop)
    }
}

enum UpdateLoopControl {
    Continue,
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateTrigger<'a> {
    Scheduled,
    Cli,
    Manual,
    RestoreProduction(&'a str),
}

// Preserve a reported skip across both installer paths without masking real failures.
#[derive(Debug)]
struct CliUpdateSkipped;

impl std::fmt::Display for CliUpdateSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("daemon update skipped")
    }
}

async fn ensure_allowed(daemon: &Daemon, trigger: UpdateTrigger<'_>) -> Result<()> {
    if trigger == UpdateTrigger::Cli {
        anyhow::ensure!(CliUpdate::allowed(daemon).await?, CliUpdateSkipped);
        return Ok(());
    }
    crate::update_policy::ensure_allowed(daemon).await
}

// Keep one listener through download, installation and restart retries.
fn foreground_cancellation() -> Result<impl Future<Output = Option<()>>> {
    #[cfg(unix)]
    let mut terminate = signal(SignalKind::terminate())?;
    #[cfg(windows)]
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        #[cfg(unix)]
        tokio::select! {
            signal = terminate.recv() => signal,
            _ = tokio::signal::ctrl_c() => Some(()),
        }
        #[cfg(windows)]
        interrupt.recv().await
    })
}

async fn update_once(
    http: &impl InstallerHttp,
    daemon: &Daemon,
    running_updater_identity: &ExecutableIdentity,
    cancellation: impl Future<Output = Option<()>>,
    trigger: UpdateTrigger<'_>,
) -> Result<(UpdateLoopControl, Option<RestartIfRunningOutcome>)> {
    ensure_allowed(daemon, trigger).await?;
    if trigger == UpdateTrigger::Scheduled
        && !UpdaterSettings::load(&daemon.settings_file)
            .await?
            .auto_update_enabled
    {
        return Ok((UpdateLoopControl::Stop, None));
    }
    if release_selection_unstable(daemon, trigger)? {
        // An installer can be between changing current and publishing its
        // latest-channel marker. Retry after the interval instead of exiting.
        return Ok((UpdateLoopControl::Continue, None));
    }
    let (package_root, _, previous_release) = selected_release(daemon)?;
    let codex_home = package_root
        .parent()
        .and_then(Path::parent)
        .context("daemon package root has no Codex home")?;
    let (installer_mode, installer_guard) =
        if let UpdateTrigger::RestoreProduction(expected) = trigger {
            anyhow::ensure!(
                previous_release == expected,
                "daemon selection changed; retry the update"
            );
            (
                InstallerMode::RestoreProduction(&previous_release),
                "CODEX_INSTALL_IF_CURRENT",
            )
        } else {
            (
                InstallerMode::Update(&previous_release),
                "CODEX_INSTALL_IF_LATEST",
            )
        };
    let started = std::time::Instant::now();
    let mut cancellation = std::pin::pin!(cancellation);
    let script = tokio::select! {
        result = fetch_installer_script(http) => crate::diagnostics::result("installer_fetch", started, result)?,
        _ = &mut cancellation => return Ok((UpdateLoopControl::Stop, None)),
    };
    anyhow::ensure!(
        script
            .windows(installer_guard.len())
            .any(|window| window == installer_guard.as_bytes()),
        "standalone installer does not support {installer_guard} guarded updates"
    );
    if package_root.ends_with("app-server-daemon") {
        anyhow::ensure!(
            script
                .windows(b"CODEX_INSTALL_DAEMON_ONLY".len())
                .any(|window| window == b"CODEX_INSTALL_DAEMON_ONLY"),
            "installer does not support daemon-owned packages"
        );
    }
    ensure_allowed(daemon, trigger).await?;
    if trigger == UpdateTrigger::Scheduled
        && !UpdaterSettings::load(&daemon.settings_file)
            .await?
            .auto_update_enabled
    {
        return Ok((UpdateLoopControl::Stop, None));
    }
    if release_selection_unstable(daemon, trigger)? {
        return Ok((UpdateLoopControl::Continue, None));
    }
    anyhow::ensure!(
        crate::managed_install::package_root(codex_home) == package_root,
        "daemon package root changed during the update; retry the command"
    );
    let started = std::time::Instant::now();
    #[cfg(unix)]
    if matches!(
        crate::diagnostics::result(
            "installer_run",
            started,
            run_installer_script(
                &script,
                installer_mode,
                trigger,
                &package_root,
                &mut cancellation
            )
            .await
        )?,
        UpdateLoopControl::Stop
    ) {
        return Ok((UpdateLoopControl::Stop, None));
    }
    #[cfg(windows)]
    tokio::select! {
        result = run_installer_script(&script, installer_mode, trigger, &package_root) => { crate::diagnostics::result("installer_run", started, result)?; },
        _ = &mut cancellation => return Ok((UpdateLoopControl::Stop, None)),
    }
    anyhow::ensure!(
        trigger == UpdateTrigger::Scheduled || daemon.is_stable_standalone_release()?,
        "installer did not select a stable latest release; retry the update"
    );
    if release_selection_unstable(daemon, trigger)? {
        return Ok((UpdateLoopControl::Continue, None));
    }

    let managed_codex_bin =
        resolved_managed_codex_bin(&daemon.current_managed_codex_bin()?).await?;
    crate::diagnostics::event(
        "package_selected",
        serde_json::json!({
            "release": selected_release(daemon).ok().map(|(_, _, release)| release),
            "trigger": if trigger == UpdateTrigger::Scheduled { "scheduled" } else { "manual" },
        }),
    );
    let restart_mode = match trigger {
        UpdateTrigger::Cli | UpdateTrigger::Manual | UpdateTrigger::RestoreProduction(_) => {
            RestartMode::IfBinaryOrVersionChanged
        }
        // Updater adoption does not imply daemon replacement.
        UpdateTrigger::Scheduled
            if executable_identity(&managed_codex_bin).await? != *running_updater_identity =>
        {
            RestartMode::IfBinaryOrVersionChanged
        }
        UpdateTrigger::Scheduled => RestartMode::IfVersionChanged,
    };

    loop {
        if cancellation.as_mut().now_or_never().is_some() {
            return Ok((UpdateLoopControl::Stop, None));
        }
        match daemon
            .try_restart_if_running(restart_mode, &managed_codex_bin, &package_root)
            .await?
        {
            RestartIfRunningOutcome::Busy => {
                tokio::select! {
                    _ = sleep(RESTART_RETRY_INTERVAL) => {},
                    _ = &mut cancellation => return Ok((UpdateLoopControl::Stop, None)),
                }
            }
            RestartIfRunningOutcome::Restarted => {
                return Ok((
                    UpdateLoopControl::Continue,
                    Some(RestartIfRunningOutcome::Restarted),
                ));
            }
            RestartIfRunningOutcome::NotRunning => {
                return Ok((
                    UpdateLoopControl::Continue,
                    Some(RestartIfRunningOutcome::NotRunning),
                ));
            }
            RestartIfRunningOutcome::AlreadyCurrent
                if restart_mode == RestartMode::IfBinaryOrVersionChanged =>
            {
                anyhow::ensure!(
                    daemon.is_stable_standalone_release()?
                        && resolved_managed_codex_bin(&daemon.current_managed_codex_bin()?).await?
                            == managed_codex_bin,
                    "managed daemon changed during the update; retry"
                );
                return Ok((
                    UpdateLoopControl::Continue,
                    Some(RestartIfRunningOutcome::AlreadyCurrent),
                ));
            }
            RestartIfRunningOutcome::NotReady
                if trigger == UpdateTrigger::Scheduled
                    && restart_mode == RestartMode::IfBinaryOrVersionChanged =>
            {
                return Ok((
                    UpdateLoopControl::Continue,
                    Some(RestartIfRunningOutcome::NotReady),
                ));
            }
            RestartIfRunningOutcome::NotReady | RestartIfRunningOutcome::AlreadyCurrent => {
                anyhow::ensure!(
                    trigger == UpdateTrigger::Scheduled,
                    "managed daemon could not restart; retry when it is ready"
                );
                return Ok((
                    if daemon.is_stable_standalone_release()? {
                        UpdateLoopControl::Continue
                    } else {
                        UpdateLoopControl::Stop
                    },
                    None,
                ));
            }
        }
    }
}

fn release_selection_unstable(daemon: &Daemon, trigger: UpdateTrigger<'_>) -> Result<bool> {
    if daemon.is_stable_standalone_release()?
        || matches!(trigger, UpdateTrigger::RestoreProduction(_))
            && manual_update::supported(daemon)?
    {
        return Ok(false);
    }
    anyhow::ensure!(
        trigger == UpdateTrigger::Scheduled,
        "standalone install selection changed during the update"
    );
    Ok(true)
}

fn selected_release(daemon: &Daemon) -> Result<(std::path::PathBuf, std::path::PathBuf, String)> {
    let home = daemon
        .settings_file
        .parent()
        .and_then(Path::parent)
        .context("daemon settings path has no Codex home")?;
    let root = crate::managed_install::package_root(home);
    let release = std::fs::canonicalize(root.join("current"))?;
    let name = release
        .file_name()
        .context("managed release has no name")?
        .to_string_lossy()
        .into_owned();
    Ok((root, release, name))
}

async fn current_updater_identity() -> Result<ExecutableIdentity> {
    let current_exe =
        std::env::current_exe().context("failed to resolve current updater executable")?;
    executable_identity(&current_exe).await
}

#[cfg(unix)]
pub(crate) fn reexec_managed_updater(managed_codex_bin: &Path, state_dir: &Path) -> Result<()> {
    let mut command = StdCommand::new(managed_codex_bin);
    command.args(["app-server", "daemon", "pid-update-loop"]);
    crate::background_command::set_working_directory(&mut command, state_dir)?;
    let err = command.exec();
    Err(err).with_context(|| {
        format!(
            "failed to replace updater with managed Codex binary {}",
            managed_codex_bin.display()
        )
    })
}

enum InstallerMode<'a> {
    Update(&'a str),
    RestoreProduction(&'a str),
    Migration,
}

async fn run_installer_script(
    script: &[u8],
    mode: InstallerMode<'_>,
    trigger: UpdateTrigger<'_>,
    package_root: &Path,
    #[cfg(unix)] terminate: impl std::future::Future<Output = Option<()>>,
) -> Result<UpdateLoopControl> {
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("/bin/sh");
        command.arg("-s");
        command.process_group(0);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let system_root = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").context("SystemRoot is not set")?,
        );
        anyhow::ensure!(system_root.is_absolute(), "SystemRoot must be absolute");
        let mut command =
            Command::new(system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); try { Invoke-Expression ([Console]::In.ReadToEnd()) } catch { Write-Error $_; exit 1 }"])
            .kill_on_drop(true);
        command
    };
    let (latest_guard, current_guard, previous_release, defer_selection) = match mode {
        InstallerMode::Update(release) => ("1", "0", release, "0"),
        InstallerMode::RestoreProduction(release) => ("0", "1", release, "0"),
        InstallerMode::Migration => ("0", "0", "", "1"),
    };
    // Isolate codex update from the project without changing other installers’ relative paths.
    let installer_dir;
    if trigger == UpdateTrigger::Cli {
        installer_dir = tempfile::tempdir()?;
        crate::background_command::set_working_directory(
            command.as_std_mut(),
            installer_dir.path(),
        )?;
        #[cfg(unix)]
        // TMPDIR can be inside the checkout. Resolve relative PATH entries from /.
        command
            .current_dir("/")
            .env("TMPDIR", std::path::absolute(installer_dir.path())?);
    }
    let mut child = command
        .env(
            "CODEX_HOME",
            package_root
                .parent()
                .and_then(Path::parent)
                .context("package root has no Codex home")?,
        )
        .env("CODEX_INSTALL_DEFER_SELECTION", defer_selection)
        .env(
            "CODEX_INSTALL_DAEMON_ONLY",
            if package_root.ends_with("app-server-daemon") {
                "1"
            } else {
                "0"
            },
        )
        .env("CODEX_RELEASE", "latest")
        .env("CODEX_NON_INTERACTIVE", "1")
        .env("CODEX_INSTALL_IF_LATEST", latest_guard)
        .env("CODEX_INSTALL_IF_CURRENT", current_guard)
        .env("CODEX_UPDATE_FROM_RELEASE", previous_release)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to invoke standalone Codex updater")?;
    let mut stderr = child
        .stderr
        .take()
        .context("standalone Codex updater stderr was unavailable")?;
    let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(
        INSTALLER_STDERR_TAIL_BYTES,
    )));
    let captured_tail = Arc::clone(&stderr_tail);
    let mut stderr_task = tokio::spawn(async move {
        let mut buf = [0; 4096];
        loop {
            let read = stderr.read(&mut buf).await?;
            if read == 0 {
                return Ok::<_, std::io::Error>(());
            }
            let Ok(mut tail) = captured_tail.lock() else {
                return Ok(());
            };
            if read >= INSTALLER_STDERR_TAIL_BYTES {
                tail.clear();
                tail.extend(
                    buf[read - INSTALLER_STDERR_TAIL_BYTES..read]
                        .iter()
                        .copied(),
                );
            } else {
                let retained = INSTALLER_STDERR_TAIL_BYTES - read;
                if tail.len() > retained {
                    let remove = tail.len() - retained;
                    tail.drain(..remove);
                }
                tail.extend(buf[..read].iter().copied());
            }
        }
    });
    #[cfg(windows)]
    let _installer_job = crate::backend::windows::installer_job(&child)?;
    let mut stdin = child
        .stdin
        .take()
        .context("standalone Codex updater stdin was unavailable")?;
    #[cfg(unix)]
    let mut terminate = std::pin::pin!(terminate);
    #[cfg(unix)]
    let write_result = tokio::select! {
        result = stdin.write_all(script) => Some(result),
        _ = &mut terminate => None,
    };
    #[cfg(windows)]
    let write_result = Some(stdin.write_all(script).await);
    drop(stdin);
    #[cfg(unix)]
    if write_result.is_none() {
        cancel_installer(&mut child, package_root).await;
        stderr_task.abort();
        return Ok(UpdateLoopControl::Stop);
    }
    if let Some(Err(err)) = write_result {
        stderr_task.abort();
        return Err(err).context("failed to pass standalone Codex updater to shell");
    }
    #[cfg(unix)]
    let status = tokio::select! {
        result = child.wait() => result,
        _ = &mut terminate => {
            cancel_installer(&mut child, package_root).await;
            return Ok(UpdateLoopControl::Stop);
        }
    };
    #[cfg(windows)]
    let status = child.wait().await;
    let status = match status {
        Ok(status) => status,
        Err(err) => {
            stderr_task.abort();
            return Err(err).context("failed to wait for standalone Codex updater");
        }
    };

    if status.success() {
        stderr_task.abort();
        Ok(UpdateLoopControl::Continue)
    } else {
        let _ = tokio::time::timeout(INSTALLER_STDERR_DRAIN_TIMEOUT, &mut stderr_task).await;
        stderr_task.abort();
        let bytes = stderr_tail
            .lock()
            .map(|tail| tail.iter().copied().collect::<Vec<_>>())
            .unwrap_or_default();
        let detail = String::from_utf8_lossy(&bytes);
        let detail = detail.trim();
        if detail.is_empty() {
            anyhow::bail!("standalone Codex updater exited with status {status}")
        }
        anyhow::bail!("standalone Codex updater exited with status {status}:\n{detail}")
    }
}

#[cfg(unix)]
async fn cancel_installer(child: &mut tokio::process::Child, package_root: &Path) {
    let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) else {
        return;
    };
    // Let the shell's EXIT/TERM trap release the installer lock first.
    unsafe { libc::kill(-pid, libc::SIGTERM) };
    sleep(Duration::from_secs(2)).await;
    // Keep the shell unreaped until after the group kill, so its PID cannot
    // be reused while descendants that ignored TERM are still running.
    unsafe { libc::kill(-pid, libc::SIGKILL) };
    // A forced kill can bypass the shell trap on hosts using the mkdir lock.
    // The lock is ours only if its recorded owner is this still-unreaped shell.
    let lock = package_root.join("install.lock.d");
    if std::fs::read_to_string(lock.join("pid")).is_ok_and(|owner| owner.trim() == pid.to_string())
    {
        let _ = std::fs::remove_dir_all(lock);
    }
    let _ = child.wait().await;
}

async fn fetch_installer_script(http: &impl InstallerHttp) -> Result<Vec<u8>> {
    match http.get(INSTALL_URL).await? {
        InstallerResponse::Success(body) => Ok(body),
        InstallerResponse::Unsuccessful { status } => {
            anyhow::bail!("standalone Codex updater request failed with status {status}")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallerResponse {
    Success(Vec<u8>),
    Unsuccessful { status: u16 },
}

/// HTTP boundary used to download the standalone installer.
///
/// Implementations must issue a GET for the supplied URL, return exact response bytes for a
/// successful status, and report a non-success status without buffering its response body.
trait InstallerHttp: Send + Sync {
    fn get<'a>(
        &'a self,
        url: &'a str,
    ) -> impl std::future::Future<Output = Result<InstallerResponse>> + Send + 'a;
}

impl InstallerHttp for RouteAwareClientPool {
    async fn get(&self, url: &str) -> Result<InstallerResponse> {
        let response = RouteAwareClientPool::get(self, url)
            .send()
            .await
            .context("failed to fetch standalone Codex updater")?;
        if !response.status().is_success() {
            return Ok(InstallerResponse::Unsuccessful {
                status: response.status().as_u16(),
            });
        }
        let body = response
            .bytes()
            .await
            .context("failed to read standalone Codex updater")?
            .to_vec();
        Ok(InstallerResponse::Success(body))
    }
}

#[cfg(test)]
#[path = "update_loop_tests.rs"]
mod tests;

#[cfg(windows)]
struct Signal;

#[cfg(windows)]
impl Signal {
    async fn recv(&mut self) -> Option<()> {
        // An unreadable control path must stop the updater rather than disable shutdown.
        let _ = codex_app_server_transport::daemon_shutdown_signal().await;
        Some(())
    }
}
