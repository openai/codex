//! Detached process launch and PID publication. Hold the reservation lock until
//! the record is published, and on Windows until an updater acknowledges startup.
//! Windows children use a separate working directory to preserve the state directory ACL.
//! Recover a deleted Unix cwd without changing workspace defaults for usable directories.

use super::PidBackend;
#[cfg(windows)]
use super::PidCommandKind;
use super::PidFileState;
use super::PidRecord;
use super::read_process_start_time;
use crate::managed_install::executable_identity;
use crate::telemetry::StartFailure;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use std::process::Stdio;
use tokio::fs;
use tokio::process::Command;

impl PidBackend {
    pub(super) async fn start_inner(&self, replacement: Option<PidRecord>) -> Result<Option<u32>> {
        #[cfg(windows)]
        crate::backend::windows::ensure_not_elevated()?;
        let parent = self
            .pid_file
            .parent()
            .context("daemon pid path has no parent")?;
        codex_uds::prepare_private_socket_directory(parent)
            .await
            .with_context(|| format!("failed to create pid directory {}", parent.display()))?;
        #[cfg(unix)]
        let backend = self;
        #[cfg(windows)]
        let (backend, _directory_guard) = {
            // Pin the validated directory through publication. The returned path
            // also has the extended-length prefix tempfile needs for Win32.
            let pid_file = self.pid_file.clone();
            let (pid_file, guard) = tokio::task::spawn_blocking(move || {
                codex_uds::validate_private_socket_path(&pid_file)
            })
            .await??;
            let backend = Self {
                lock_file: pid_file.with_extension("pid.lock"),
                pid_file,
                ..self.clone()
            };
            (backend, guard)
        };
        backend
            .start_in_pid_directory(&self.pid_file, replacement)
            .await
    }

    async fn start_in_pid_directory(
        &self,
        original_pid_file: &std::path::Path,
        replacement: Option<PidRecord>,
    ) -> Result<Option<u32>> {
        let parent = original_pid_file
            .parent()
            .context("daemon pid path has no parent")?;
        #[cfg(windows)]
        let workdir = {
            let workdir = parent.join("workdir");
            fs::create_dir_all(&workdir).await.with_context(|| {
                format!(
                    "failed to create daemon working directory {}",
                    workdir.display()
                )
            })?;
            workdir
        };
        let reservation_lock = self.acquire_reservation_lock().await?;
        // On Windows the lock alone reserves a fresh launch. An empty PID file
        // would force a replacing rename, which some private directories deny.
        let reserved_empty_file = loop {
            #[cfg(windows)]
            if !fs::try_exists(&self.pid_file).await? {
                break false;
            }
            #[cfg(unix)]
            match fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&self.pid_file)
                .await
            {
                Ok(_) => break true,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("failed to reserve pid file {}", self.pid_file.display())
                    });
                }
            }
            match self.read_pid_file_state_with_lock_held().await? {
                // A stale empty file may still be pending deletion on Windows.
                // Verify that the path is free before spawning the child.
                PidFileState::Missing => continue,
                PidFileState::Running(record) => {
                    if replacement.as_ref() == Some(&record) {
                        break false;
                    }
                    if replacement.is_some() {
                        if self.record_is_active(&record).await? {
                            bail!("updater ownership changed before handoff");
                        }
                        // A failed rollback may leave the dead successor's record.
                        break false;
                    }
                    if self.record_is_active(&record).await? {
                        return Ok(None);
                    }
                    let _ = fs::remove_file(&self.pid_file).await;
                }
                PidFileState::Starting => unreachable!("lock holder cannot observe starting"),
            }
        };
        // Pin the selected release across installer symlink/junction retargeting.
        let codex_bin = fs::canonicalize(&self.codex_bin)
            .await
            .unwrap_or_else(|_| self.codex_bin.clone());
        let launched_identity =
            if matches!(self.command_kind, super::PidCommandKind::AppServer { .. }) {
                executable_identity(&codex_bin).await.ok()
            } else {
                None
            };
        let mut command = Command::from(codex_utils_process::background_command(&codex_bin));
        let stderr_log = match self.open_stderr_log().await {
            Ok(stderr_log) => stderr_log,
            Err(err) => {
                if reserved_empty_file {
                    let _ = fs::remove_file(&self.pid_file).await;
                }
                return Err(err);
            }
        };
        command
            // Handoff suppression belongs to the foreground CLI, not its long-lived children.
            .env_remove(crate::telemetry::HANDOFF_ENV)
            .args(self.command_args().iter().map(std::borrow::Cow::as_ref))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_log.into_std().await));
        // Older or pinned managed binaries may predate this optional startup flag.
        let managed_app_server =
            matches!(self.command_kind, super::PidCommandKind::AppServer { .. });
        if managed_app_server
            && matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    Command::new(&codex_bin)
                        .args(["app-server", "--managed-daemon", "--help"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .status(),
                ).await,
                Ok(Ok(status)) if status.success()
            )
        {
            command.arg("--managed-daemon");
        } else if managed_app_server {
            let codex_home = parent
                .parent()
                .context("daemon pid path has no Codex home")?;
            let recovery_file = codex_app_server_transport::daemon_recovery_file_path(codex_home);
            match fs::remove_file(&recovery_file).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(path = %recovery_file.display(), %err, "failed to clear daemon recovery state before legacy launch");
                }
            }
        }
        if let Some((key, value)) = self.command_env() {
            command.env(key, value);
        }

        crate::background_command::set_working_directory(command.as_std_mut(), parent)?;

        #[cfg(unix)]
        {
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
            // A Windows process pins its working directory for its lifetime.
            // Keep both managed children out of the launching project's directory.
            // Sandbox setup may broaden the cwd ACL, so do not use the private state directory.
            command.current_dir(&workdir);
            // Never retry inside the parent's Job Object: that would report a
            // successful launch that dies when the terminal/SSH session closes.
            command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB);
            if matches!(self.command_kind, PidCommandKind::UpdateLoop { .. }) {
                match fs::remove_file(self.pid_file.with_extension("ready")).await {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err).context("failed to clear updater readiness"),
                }
            }
            match self.command_kind {
                PidCommandKind::AppServer { .. } => {
                    command.env(codex_app_server_transport::DAEMON_SHUTDOWN_SOCKET_ENV, "1");
                }
                PidCommandKind::UpdateLoop { .. } => {
                    match fs::remove_file(self.pid_file.with_extension("shutdown")).await {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            return Err(err).context("failed to clear updater shutdown request");
                        }
                    }
                    // After launch the updater must watch the same path stop_with_grace writes.
                    command.env(
                        codex_app_server_transport::DAEMON_SHUTDOWN_FILE_ENV,
                        original_pid_file.with_extension("shutdown"),
                    );
                }
            }
        }

        let started = std::time::Instant::now();
        #[cfg(windows)]
        let child = super::super::windows::spawn_without_inheriting_stdio(&mut command);
        #[cfg(not(windows))]
        let child = command.spawn().map_err(anyhow::Error::from);
        let child = crate::diagnostics::result("process_spawn", started, child);
        let mut child = match child {
            Ok(child) => child,
            Err(err) => {
                if reserved_empty_file {
                    let _ = fs::remove_file(&self.pid_file).await;
                }
                return Err(err).with_context(|| {
                    let job_hint = if cfg!(windows) {
                        " (the Windows host job must allow breakaway)"
                    } else {
                        ""
                    };
                    StartFailure::Spawn(format!(
                        "failed to spawn detached app-server process using {}{job_hint}",
                        self.codex_bin.display()
                    ))
                });
            }
        };
        let pid = child
            .id()
            .context("spawned app-server process has no pid")?;
        crate::diagnostics::event("process_spawned", serde_json::json!({ "pid": pid }));
        let started = std::time::Instant::now();
        let record = async {
            let start_time = read_process_start_time(pid).await;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let details = super::identity::read_process_details(pid).await.ok();
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let details = None;
            // BusyBox ps may reject our arguments. Only a live /proc identity
            // can substitute for the legacy timestamp, which ps never returns empty.
            let process_start_time =
                if cfg!(target_os = "linux") && matches!(details, Some((false, _))) {
                    start_time.unwrap_or_default()
                } else {
                    start_time?
                };
            anyhow::Ok(PidRecord {
                pid,
                process_start_time,
                process_identity: details.map(|(_, identity)| identity),
                executable_identity: launched_identity,
            })
        }
        .await;
        let stage = "process_identity";
        let record = match crate::diagnostics::result(stage, started, record) {
            Ok(record) => record,
            Err(err) => {
                let exited = managed_app_server && matches!(child.try_wait(), Ok(Some(_)));
                if !exited {
                    let _ = self.terminate_process(pid);
                }
                let mut context =
                    format!("failed to record pid-managed app-server process {pid} startup");
                let failure =
                    super::super::append_stderr_log_tail_context(&self.pid_file, &mut context)
                        .await;
                if reserved_empty_file {
                    let _ = fs::remove_file(&self.pid_file).await;
                }
                return if exited {
                    Err(err).context(StartFailure::EarlyChildExit(stage, failure, context))
                } else {
                    Err(err).context(StartFailure::Backend(stage, context))
                };
            }
        };
        let contents = serde_json::to_vec(&record).context("failed to serialize pid record")?;
        let temp_pid_file = self.pid_file.with_extension("pid.tmp");
        let started = std::time::Instant::now();
        let stage = "pid_write";
        if let Err(err) = crate::diagnostics::result(
            stage,
            started,
            fs::write(&temp_pid_file, &contents)
                .await
                .map_err(anyhow::Error::from),
        ) {
            let _ = self.terminate_process(pid);
            if reserved_empty_file {
                let _ = fs::remove_file(&self.pid_file).await;
            }
            return Err(err).with_context(|| {
                StartFailure::Backend(
                    stage,
                    format!("failed to write pid temp file {}", temp_pid_file.display()),
                )
            });
        }
        let started = std::time::Instant::now();
        let stage = "pid_publish";
        let publish = if cfg!(windows) && replacement.is_none() {
            // persist_noclobber uses MoveFileExW without MOVEFILE_REPLACE_EXISTING.
            let temp_pid_file = temp_pid_file.clone();
            let pid_file = self.pid_file.clone();
            tokio::task::spawn_blocking(move || {
                tempfile::TempPath::try_from_path(temp_pid_file)?
                    .persist_noclobber(pid_file)
                    .map_err(std::io::Error::from)
            })
            .await
            .unwrap_or_else(|err| Err(std::io::Error::other(err)))
        } else {
            fs::rename(&temp_pid_file, &self.pid_file).await
        };
        if let Err(err) =
            crate::diagnostics::result(stage, started, publish.map_err(anyhow::Error::from))
        {
            let _ = self.terminate_process(pid);
            let _ = fs::remove_file(&temp_pid_file).await;
            if reserved_empty_file {
                let _ = fs::remove_file(&self.pid_file).await;
            }
            return Err(err).with_context(|| {
                StartFailure::Backend(
                    stage,
                    format!("failed to publish pid file {}", self.pid_file.display()),
                )
            });
        }
        #[cfg(windows)]
        if matches!(self.command_kind, PidCommandKind::UpdateLoop { .. }) {
            self.finish_updater_start(&record, replacement.as_ref())
                .await?;
        }
        drop(reservation_lock);
        Ok(Some(pid))
    }
}
