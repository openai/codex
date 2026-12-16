//! Prepare the Linux sandbox helper command for bubblewrap or legacy Landlock.

use crate::LinuxSandboxPidNamespace;
use crate::SandboxExecRequest;
use crate::SandboxTransformError;
use crate::manager::SandboxBackend;
use crate::manager::launch::LinuxBinding;
use codex_network_proxy::ManagedNetworkSandboxContext;
#[cfg(any(target_os = "linux", test))]
use codex_protocol::models::PermissionProfile;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::ffi::OsStr;
use std::path::Path;

#[cfg(target_os = "linux")]
mod route_reports;

#[cfg(target_os = "linux")]
pub use crate::manager::launch::credential_files;

#[cfg(target_os = "linux")]
pub(crate) mod pinned {
    use once_cell::sync::OnceCell;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::OnceLock;

    static SELF_HELPER: OnceLock<SelfHelper> = OnceLock::new();

    type SealBwrap = Box<dyn FnMut() -> io::Result<Option<File>> + Send>;

    enum SealedBwrap {
        Pending(SealBwrap),
        Ready(Option<File>),
        Rejected,
        Unsupported,
    }

    struct SelfHelper {
        exe: PathBuf,
        alias: Option<PathBuf>,
        sealed_bwrap: Mutex<SealedBwrap>,
        route_reports: OnceCell<UnixStream>,
    }

    /// Register this process's helper paths and retain the opened bundle until
    /// the first gate-enabled self-helper launch consumes the initializer.
    pub fn register_self_helper(
        exe: PathBuf,
        alias: Option<PathBuf>,
        mut seal_bwrap: impl FnMut() -> io::Result<Option<File>> + Send + 'static,
    ) {
        let seal_and_report = move || {
            let started = std::time::Instant::now();
            let bundle = seal_bwrap();
            let outcome = match &bundle {
                Ok(Some(_)) => Some("sealed"),
                Ok(None) => None,
                Err(err) if err.kind() == io::ErrorKind::Unsupported => Some("unsupported"),
                Err(_) => Some("error"),
            };
            if let Some(outcome) = outcome {
                let _ = codex_otel::record_global_duration(
                    "codex.linux_sandbox.bwrap_seal.duration",
                    started.elapsed(),
                    &[("outcome", outcome)],
                );
            }
            bundle
        };
        let _ = SELF_HELPER.set(SelfHelper {
            exe,
            alias,
            sealed_bwrap: Mutex::new(SealedBwrap::Pending(Box::new(seal_and_report))),
            route_reports: Default::default(),
        });
    }

    pub(crate) fn prepare(
        exe: &Path,
        exec: &mut crate::SandboxExecRequest,
        gate_enabled: impl FnOnce() -> bool,
    ) {
        let Some(helper) = SELF_HELPER.get() else {
            return;
        };
        if (helper.exe != exe && helper.alias.as_deref() != Some(exe)) || !gate_enabled() {
            return;
        }
        let Some(saved_exe) = helper.exe.to_str() else {
            return;
        };
        exec.native_program = None;
        exec.command[0] = "/proc/self/exe".into();
        exec.command
            .insert(1, format!("--pin-inner-helper-with-fallback={saved_exe}"));
        let mut bundle = helper
            .sealed_bwrap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outcome = match &mut *bundle {
            SealedBwrap::Pending(seal) => match seal() {
                Ok(file) => Some(SealedBwrap::Ready(file)),
                Err(err) if err.kind() == io::ErrorKind::InvalidData => Some(SealedBwrap::Rejected),
                Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                    Some(SealedBwrap::Unsupported)
                }
                Err(_) => None,
            },
            SealedBwrap::Ready(_) | SealedBwrap::Rejected | SealedBwrap::Unsupported => None,
        };
        if let Some(outcome) = outcome {
            *bundle = outcome;
        }
        match &*bundle {
            SealedBwrap::Ready(Some(file)) => {
                let fd = file.as_raw_fd();
                exec.attached_fds.push(fd);
                exec.command.insert(2, format!("--bundled-bwrap-fd={fd}"));
            }
            SealedBwrap::Unsupported => {
                exec.command.insert(2, "--allow-unsealed-bwrap".into());
            }
            SealedBwrap::Rejected => {
                exec.command.insert(2, "--bundled-bwrap-rejected".into());
            }
            SealedBwrap::Pending(_) | SealedBwrap::Ready(None) => {}
        }
        if codex_otel::global().is_some()
            && let Ok(sender) = helper
                .route_reports
                .get_or_try_init(super::route_reports::open)
        {
            let fd = sender.as_raw_fd();
            exec.attached_fds.push(fd);
            exec.command.insert(2, format!("--inner-route-fd={fd}"));
        }
    }
}

#[cfg(target_os = "linux")]
pub use pinned::register_self_helper;

/// Managed proxy and socket grants belong to bubblewrap. Legacy Landlock is a compatibility mode.
enum LinuxSandboxMode<'a> {
    Bubblewrap {
        managed_network: Option<&'a ManagedNetworkSandboxContext>,
    },
    LegacyLandlock,
}

impl<'a> LinuxSandboxMode<'a> {
    fn resolve(
        use_legacy_landlock: bool,
        managed_network: Option<&'a ManagedNetworkSandboxContext>,
    ) -> Self {
        if uses_legacy_landlock(use_legacy_landlock, managed_network.is_some()) {
            Self::LegacyLandlock
        } else {
            Self::Bubblewrap { managed_network }
        }
    }

    #[cfg(target_os = "linux")]
    fn ensure_supported_on_wsl1(
        &self,
        permission_profile: &PermissionProfile,
    ) -> Result<(), SandboxTransformError> {
        let requires_bubblewrap = match self {
            Self::Bubblewrap { managed_network } => {
                managed_network.is_some()
                    || !permission_profile
                        .file_system_sandbox_policy()
                        .has_full_disk_write_access()
            }
            Self::LegacyLandlock => false,
        };
        if requires_bubblewrap {
            return Err(SandboxTransformError::Wsl1UnsupportedForBubblewrap);
        }
        Ok(())
    }
}

// Proxy routing needs bubblewrap's isolated network namespace.
pub(super) fn uses_legacy_landlock(requested: bool, enforce_managed_network: bool) -> bool {
    requested && !enforce_managed_network
}

pub(super) struct Linux<'a> {
    pub(super) pid_namespace: LinuxSandboxPidNamespace,
    pub(super) transparent_tcp: bool,
    pub(super) sandbox_exe: Option<&'a Path>,
    pub(super) use_legacy_landlock: bool,
    pub(super) route: Option<ManagedNetworkSandboxContext>,
    pub(super) binding: Option<LinuxBinding>,
}

impl SandboxBackend for Linux<'_> {
    fn prepare(
        &mut self,
        exec: &mut SandboxExecRequest,
        cwd: &AbsolutePathBuf,
        policy_cwd: &AbsolutePathBuf,
    ) -> Result<(), SandboxTransformError> {
        let exe = self
            .sandbox_exe
            .ok_or(SandboxTransformError::MissingLinuxSandboxExecutable)?;
        #[cfg(unix)]
        let bound_cwd = self
            .binding
            .as_mut()
            .and_then(|binding| binding.command_cwd.take());
        #[cfg(unix)]
        let cwd = if let Some(bound) = &bound_cwd {
            exec.cwd = codex_utils_path_uri::PathUri::from_abs_path(&bound.path);
            &bound.path
        } else {
            cwd
        };
        #[cfg(unix)]
        let encoded = crate::linux_policy::linux_helper_permissions(exec, self.binding.as_ref())
            .map_err(SandboxTransformError::InvalidPolicy)?;
        #[cfg(unix)]
        let (helper_permissions, implicit_tmpdir_root) = (
            encoded.as_ref().unwrap_or(&exec.permission_profile),
            self.binding
                .as_ref()
                .and_then(|bound| bound.implicit_tmpdir_root.as_deref()),
        );
        #[cfg(not(unix))]
        let (helper_permissions, implicit_tmpdir_root) = {
            let _ = &self.binding;
            (&exec.permission_profile, None::<&Path>)
        };
        let mode = LinuxSandboxMode::resolve(self.use_legacy_landlock, self.route.as_ref());
        #[cfg(target_os = "linux")]
        if crate::bwrap::is_wsl1() {
            mode.ensure_supported_on_wsl1(helper_permissions)?;
        }
        // Only the outer launcher builds mounts. An older helper can still read the
        // ordinary profile and enforce the frozen literal paths.
        let invalid = |err: serde_json::Error| SandboxTransformError::InvalidPolicy(err.into());
        let profile_json = if let Some(tmpdir) = implicit_tmpdir_root {
            let mut json = serde_json::to_value(helper_permissions).map_err(invalid)?;
            json["ambient_tmpdir"] = serde_json::to_value(tmpdir).map_err(invalid)?;
            json.to_string()
        } else {
            serde_json::to_string(helper_permissions).map_err(invalid)?
        };
        let program = exe.to_string_lossy().into_owned();
        let mut args = create_linux_sandbox_command_args_for_permission_profile(
            std::mem::take(&mut exec.command),
            cwd,
            profile_json,
            policy_cwd,
            mode,
        );
        #[cfg(unix)]
        if let Some(bound) = bound_cwd {
            args.insert(0, format!("--expected-cwd-identity={}", bound.identity));
        }
        // Only the startup opt-in requires a helper that understands PID inheritance.
        if self.pid_namespace == LinuxSandboxPidNamespace::Inherit {
            args.insert(0, "--inherit-pid-namespace".to_owned());
        }
        if self
            .route
            .as_ref()
            .is_some_and(|ctx| ctx.transparent_tcp || self.transparent_tcp)
        {
            args.insert(0, "--transparent-tcp".to_owned());
        }
        exec.command = std::iter::once(program).chain(args).collect();
        // Without bwrap --argv0, the Linux helper uses its own argv[0] as the inner executable.
        let arg0 = if let Some(path) = exe.to_str()
            && exe.file_name() == Some(OsStr::new(CODEX_LINUX_SANDBOX_ARG0))
        {
            path
        } else {
            CODEX_LINUX_SANDBOX_ARG0
        };
        exec.arg0 = Some(arg0.to_owned());
        #[cfg(target_os = "linux")]
        pinned::prepare(exe, exec, || {
            codex_statsig::Gate::new("codex_linux_pin_sandbox_helpers").is_enabled()
        });
        Ok(())
    }
}

/// Basename used when the Codex executable self-invokes as the Linux sandbox
/// helper.
pub const CODEX_LINUX_SANDBOX_ARG0: &str = "codex-linux-sandbox";

/// Converts the permission profile into the CLI invocation for
/// `codex-linux-sandbox`.
///
/// A managed context selects proxy isolation; a default context keeps its
/// restrictive policy when an older caller supplies no additional details.
///
/// The helper performs the actual sandboxing (bubblewrap by default + seccomp)
/// after parsing these arguments. The profile JSON flag is emitted before
/// helper feature flags so the argv order matches the helper's CLI shape. See
/// `docs/linux_sandbox.md` for the Linux semantics.
fn create_linux_sandbox_command_args_for_permission_profile(
    command: Vec<String>,
    command_cwd: &Path,
    permission_profile_json: String,
    sandbox_policy_cwd: &Path,
    mode: LinuxSandboxMode<'_>,
) -> Vec<String> {
    let sandbox_policy_cwd = sandbox_policy_cwd
        .to_str()
        .unwrap_or_else(|| panic!("cwd must be valid UTF-8"))
        .to_string();
    let command_cwd = command_cwd
        .to_str()
        .unwrap_or_else(|| panic!("command cwd must be valid UTF-8"))
        .to_string();

    let mut linux_cmd: Vec<String> = vec![
        "--sandbox-policy-cwd".to_string(),
        sandbox_policy_cwd,
        "--command-cwd".to_string(),
        command_cwd,
        "--permission-profile".to_string(),
        permission_profile_json,
    ];
    match mode {
        LinuxSandboxMode::Bubblewrap {
            managed_network: Some(context),
        } => {
            linux_cmd.push("--managed-network".to_string());
            linux_cmd.push(serde_json::to_string(context).unwrap_or_else(|err| {
                panic!("failed to serialize managed network context: {err}")
            }));
        }
        LinuxSandboxMode::Bubblewrap {
            managed_network: None,
        } => {}
        LinuxSandboxMode::LegacyLandlock => linux_cmd.push("--use-legacy-landlock".to_string()),
    }
    linux_cmd.push("--".to_string());
    linux_cmd.extend(command);
    linux_cmd
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
