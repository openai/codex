//! Bounded observations for foreground callers. This module never exports telemetry;
//! in particular, the detached updater must not create a telemetry provider.

use std::io::ErrorKind;
use std::path::Path;

/// Shared reason for the failed daemon attempt and a confirmed embedded launch.
pub const WINDOWS_DETACH_RESTRICTED: &str = "windows_detach_restricted";

/// Classify the child's existing fatal diagnostic locally. Only fixed labels leave
/// the launcher, and a bare filesystem error cannot identify a socket collision.
pub(crate) fn child_failure(stderr: &str) -> &'static str {
    for line in stderr.lines().rev() {
        if let Some(message) = line.strip_prefix("Error: ") {
            if message.starts_with("app-server control socket path exists and is not a socket: ")
                || message.starts_with("app-server control socket is already in use at ")
            {
                return "socket_already_exists";
            }
            if message.starts_with("app-server socket directory ")
                || message.starts_with("socket parent must be ")
                || message.starts_with("socket directory ")
                || message == "untrusted socket directory"
            {
                return "socket_setup";
            }
            if message.starts_with("failed to initialize sqlite state runtime ") {
                return "sqlite";
            }
            if message == "remote control is disabled by managed requirements"
                || message
                    == "windows.require_mxc = true requires MXC to be selected on this Windows host"
                || message == "authentication requirements do not permit any usable login method"
                || (message.starts_with("exec-server protocol error: environment `")
                    && message.ends_with("` must set exactly one of url or program"))
                || (message.starts_with("exec-server protocol error: environment id `")
                    && message.ends_with("` is duplicated"))
                || (message.starts_with("exec-server protocol error: default environment `")
                    && message.ends_with("` is not configured"))
                || message.starts_with("error parsing -c overrides: ")
                || message.starts_with("error loading default config after config error: ")
                || message.starts_with("error loading otel config: ")
                || message
                    .starts_with("exec-server protocol error: failed to read environment config `")
                || message
                    .starts_with("exec-server protocol error: failed to parse environment config `")
            {
                return "configuration";
            }
            // ConfigLoadError renders as <path>:<line>:<column>: <message>.
            if let Some((location, _)) = message.split_once(": ")
                && let Some((path, column)) = location.rsplit_once(':')
                && let Some((path, row)) = path.rsplit_once(':')
                && row.parse::<usize>().is_ok()
                && column.parse::<usize>().is_ok()
                && matches!(
                    path.rsplit(['/', '\\']).next(),
                    Some("config.toml" | "requirements.toml")
                )
            {
                return "configuration";
            }
            // The launcher and its child share an OS, even when their versions differ.
            let os_error = message
                .strip_suffix(')')
                .and_then(|s| s.rsplit_once(" (os error "))
                .and_then(|(_, code)| code.parse().ok())
                .map(std::io::Error::from_raw_os_error);
            if matches!(&os_error, Some(e) if e.kind() == ErrorKind::AddrInUse) {
                return "socket_already_exists";
            }
            if message == "File exists"
                || os_error.is_some_and(|e| e.kind() == ErrorKind::AlreadyExists)
            {
                return "already_exists";
            }
            return "unknown";
        }
        let main_thread =
            line.starts_with("thread 'codex-main' ") || line.starts_with("thread 'main' ");
        if line.starts_with("fatal runtime error: ")
            || (main_thread && line.contains(" panicked at "))
        {
            return "crash";
        }
    }
    "unknown"
}

/// Failure of a foreground auto-start, with the original diagnostic kept separate from the metric.
#[derive(Debug)]
pub struct StartError {
    pub error: anyhow::Error,
    stage: &'static str,
}

impl StartError {
    pub fn failure_reason(&self) -> &'static str {
        self.classification().0
    }

    pub fn failure_tags(&self) -> Vec<(&'static str, &'static str)> {
        let (reason, stage) = self.classification();
        // Only export known categories. OS codes and diagnostic text stay local.
        let kind = self.error.chain().find_map(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind)
        });
        let os_error = match kind {
            Some(ErrorKind::PermissionDenied) => "permission_denied",
            Some(ErrorKind::NotFound) => "not_found",
            Some(ErrorKind::AlreadyExists) => "already_exists",
            Some(ErrorKind::WouldBlock) => "would_block",
            Some(ErrorKind::TimedOut) => "timed_out",
            Some(ErrorKind::ConnectionRefused) => "connection_refused",
            Some(ErrorKind::InvalidInput) => "invalid_input",
            Some(ErrorKind::InvalidData) => "invalid_data",
            Some(ErrorKind::StorageFull) => "storage_full",
            Some(ErrorKind::ReadOnlyFilesystem) => "read_only_filesystem",
            Some(ErrorKind::ResourceBusy) => "resource_busy",
            Some(_) => "other",
            None => "none",
        };
        let mut tags = vec![
            ("failure_reason", reason),
            ("failure_stage", stage),
            ("os_error_kind", os_error),
        ];
        if let Some(StartFailure::EarlyChildExit(_, child, _)) = self.error.downcast_ref() {
            tags.push(("child_failure", *child));
        }
        tags
    }

    fn classification(&self) -> (&'static str, &'static str) {
        #[cfg(windows)]
        if self.error.is::<crate::DetachedLaunchRestricted>() {
            return (WINDOWS_DETACH_RESTRICTED, "process_spawn");
        }
        match self.error.downcast_ref::<StartFailure>() {
            Some(StartFailure::Spawn(_)) => ("spawn", "process_spawn"),
            Some(StartFailure::EarlyChildExit(stage, ..)) => ("early_child_exit", stage),
            Some(StartFailure::ReadinessTimeout(_)) => ("readiness_timeout", "readiness"),
            Some(StartFailure::Backend(stage, _)) => ("other", stage),
            None if self.stage == "install" => ("install", self.stage),
            None => ("other", self.stage),
        }
    }

    pub(crate) fn at(stage: &'static str) -> impl FnOnce(anyhow::Error) -> Self {
        move |error| Self { error, stage }
    }
}

impl From<anyhow::Error> for StartError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            stage: "unknown",
        }
    }
}

/// Typed anyhow context preserves both the original diagnostic and downcasts through it.
#[derive(Debug)]
pub(crate) enum StartFailure {
    Spawn(String),
    EarlyChildExit(&'static str, &'static str, String),
    Backend(&'static str, String),
    ReadinessTimeout(String),
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(message)
            | Self::EarlyChildExit(_, _, message)
            | Self::Backend(_, message)
            | Self::ReadinessTimeout(message) => f.write_str(message),
        }
    }
}

/// Suppress child reporting when the foreground TUI handoff owns the observation.
pub const HANDOFF_ENV: &str = "CODEX_DAEMON_TELEMETRY_HANDOFF";

/// Only presence and enabled state leave the settings reader, never values or contents.
/// Missing files mean defaults; unreadable or invalid settings remain unknown.
pub async fn settings_tags(codex_home: &Path) -> [(&'static str, &'static str); 4] {
    let path = codex_home
        .join(crate::STATE_DIR_NAME)
        .join(crate::SETTINGS_FILE_NAME);
    crate::settings::telemetry_tags(&path).await.unwrap_or([
        ("auto_update", "unknown"),
        ("auto_update_setting", "unknown"),
        ("update_interval_setting", "unknown"),
        ("shutdown_grace_setting", "unknown"),
    ])
}
