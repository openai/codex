use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::OsString;
use std::fs::File;
use std::os::raw::c_char;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use crate::bundled_bwrap;
use crate::bundled_bwrap::BundledBwrapLauncher;
use crate::exec_util::argv_to_cstrings;
use crate::exec_util::make_files_inheritable;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_sandboxing::ExecutableCandidate;
use codex_utils_absolute_path::AbsolutePathBuf;

#[derive(Debug)]
enum BubblewrapLauncher {
    System(SystemBwrapLauncher, ExecutableCandidate),
    Bundled(BundledBwrapLauncher),
    Sealed(File),
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SystemBwrapLauncher {
    program: AbsolutePathBuf,
    supports_argv0: bool,
    supports_fd_binds: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SystemBwrapCapabilities {
    supports_argv0: bool,
    supports_perms: bool,
    supports_fd_binds: bool,
}

static LAUNCHER: OnceLock<BubblewrapLauncher> = OnceLock::new();

pub(crate) fn exec_bwrap(plan: crate::bwrap::BwrapArgs, transparent_tcp: bool) -> ! {
    let launcher = preferred_bwrap_launcher();
    let native_fd_binds =
        !matches!(launcher, BubblewrapLauncher::System(system, _) if !system.supports_fd_binds);
    let (mut argv, preserved_files) = plan
        .render_argv(native_fd_binds)
        .unwrap_or_else(|err| crate::linux_run_main::exit_with_bwrap_build_error(err.into()));
    if argv
        .iter()
        .take_while(|arg| arg.as_os_str() != "--")
        .any(|arg| arg == "--unshare-pid")
    {
        argv.insert(1, "--as-pid-1".into());
    }

    match launcher {
        BubblewrapLauncher::System(launcher, _) => {
            make_files_inheritable(&preserved_files);
            if transparent_tcp {
                crate::tcp_net_setup::exec_setup(launcher.program.as_path(), &argv[1..]);
            }
            exec_system_bwrap(&launcher.program, argv)
        }
        BubblewrapLauncher::Bundled(launcher) => launcher.exec(argv, preserved_files),
        BubblewrapLauncher::Sealed(file) => bundled_bwrap::exec_file(file, argv, preserved_files),
        BubblewrapLauncher::Unavailable => {
            panic!(
                "bubblewrap is unavailable: no system bwrap was found on PATH and no bundled \
                 codex-resources/bwrap binary was found next to the Codex executable"
            )
        }
    }
}

// Verification flags belong to the trusted Codex stage, never the user command.
pub(crate) fn insert_mount_verification(
    argv: &mut Vec<OsString>,
    verification_args: Vec<OsString>,
) -> Result<(), String> {
    let command_separator = argv
        .iter()
        .position(|argument| argument == "--")
        .ok_or_else(|| "bubblewrap argv is missing the command separator '--'".to_string())?;
    let inner_command = command_separator + 1;
    if argv.get(inner_command).is_none() {
        return Err("bubblewrap argv is missing the inner command after '--'".to_string());
    }
    if !argv[inner_command + 1..]
        .iter()
        .take_while(|argument| argument.as_os_str() != "--")
        .any(|argument| argument == "--apply-seccomp-then-exec")
    {
        return Err("descriptor-backed mounts require the trusted inner sandbox stage".to_string());
    }
    argv.splice(inner_command + 1..inner_command + 1, verification_args);
    Ok(())
}

pub(crate) enum FdMountSupport {
    AllowLegacy,
    RequireNative,
}

/// Select the launcher once and return the system executable if it was chosen.
pub(crate) fn initialize_bwrap_launcher(
    file_system_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
    require_system: bool,
    bundled: Option<File>,
    require_sealed_bundle: bool,
    bundled_bwrap_rejected: bool,
    fd_mounts: FdMountSupport,
) -> Option<&'static ExecutableCandidate> {
    let launcher = LAUNCHER.get_or_init(|| {
        if let Some(candidate) = ExecutableCandidate::system_bwrap(file_system_policy, sandbox_policy_cwd)
            && let Some(launcher) = system_bwrap_launcher_for_path(candidate.program())
            && (launcher.supports_fd_binds || matches!(fd_mounts, FdMountSupport::AllowLegacy))
        {
            return BubblewrapLauncher::System(launcher, candidate);
        }

        if require_system {
            panic!("transparent TCP requires a supported distro bubblewrap on PATH");
        }
        if require_sealed_bundle {
            let Some(bundled) = bundled else {
                if bundled_bwrap_rejected {
                    eprintln!("bundled bubblewrap digest mismatch");
                    std::process::exit(
                        crate::BUNDLED_BWRAP_DIGEST_VERIFICATION_FAILURE_EXIT_CODE,
                    );
                }
                panic!("no supported system bubblewrap and no verified sealed copy of bundled bubblewrap");
            };
            return BubblewrapLauncher::Sealed(bundled);
        }
        match bundled_bwrap::launcher() {
            Some(launcher) => BubblewrapLauncher::Bundled(launcher),
            None if matches!(fd_mounts, FdMountSupport::RequireNative) => {
                panic!("credential projection requires bubblewrap with native descriptor mounts")
            }
            None => BubblewrapLauncher::Unavailable,
        }
    });
    match launcher {
        BubblewrapLauncher::System(_, candidate) => Some(candidate),
        BubblewrapLauncher::Bundled(_)
        | BubblewrapLauncher::Sealed(_)
        | BubblewrapLauncher::Unavailable => None,
    }
}

fn preferred_bwrap_launcher() -> &'static BubblewrapLauncher {
    LAUNCHER.get().unwrap_or_else(|| {
        panic!("bubblewrap launcher must be initialized with the command's permissions")
    })
}

fn system_bwrap_launcher_for_path(system_bwrap_path: &Path) -> Option<SystemBwrapLauncher> {
    system_bwrap_launcher_for_path_with_probe(system_bwrap_path, system_bwrap_capabilities)
}

fn system_bwrap_launcher_for_path_with_probe(
    system_bwrap_path: &Path,
    system_bwrap_capabilities: impl FnOnce(&Path) -> Option<SystemBwrapCapabilities>,
) -> Option<SystemBwrapLauncher> {
    if !system_bwrap_path.is_file() {
        return None;
    }

    let Some(SystemBwrapCapabilities {
        supports_argv0,
        supports_perms: true,
        supports_fd_binds,
    }) = system_bwrap_capabilities(system_bwrap_path)
    else {
        return None;
    };
    let system_bwrap_path = match AbsolutePathBuf::from_absolute_path(system_bwrap_path) {
        Ok(path) => path,
        Err(err) => panic!(
            "failed to normalize system bubblewrap path {}: {err}",
            system_bwrap_path.display()
        ),
    };
    Some(SystemBwrapLauncher {
        program: system_bwrap_path,
        supports_argv0,
        supports_fd_binds,
    })
}

pub(crate) fn preferred_bwrap_supports_argv0() -> bool {
    match preferred_bwrap_launcher() {
        BubblewrapLauncher::System(launcher, _) => launcher.supports_argv0,
        BubblewrapLauncher::Bundled(_)
        | BubblewrapLauncher::Sealed(_)
        | BubblewrapLauncher::Unavailable => true,
    }
}

fn system_bwrap_capabilities(system_bwrap_path: &Path) -> Option<SystemBwrapCapabilities> {
    // bubblewrap added `--argv0` in v0.9.0:
    // https://github.com/containers/bubblewrap/releases/tag/v0.9.0
    // Older distro packages (for example Ubuntu 20.04/22.04) ship builds that
    // reject `--argv0`, so use the system binary's no-argv0 compatibility path
    // in that case.
    let output = match Command::new(system_bwrap_path).arg("--help").output() {
        Ok(output) => output,
        Err(_) => return None,
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.contains("--as-pid-1") && !stderr.contains("--as-pid-1") {
        return None;
    }
    Some(SystemBwrapCapabilities {
        supports_argv0: stdout.contains("--argv0") || stderr.contains("--argv0"),
        supports_perms: stdout.contains("--perms") || stderr.contains("--perms"),
        supports_fd_binds: ["--bind-fd", "--ro-bind-fd"]
            .iter()
            .all(|flag| stdout.contains(flag) || stderr.contains(flag)),
    })
}

fn exec_system_bwrap(program: &AbsolutePathBuf, argv: Vec<OsString>) -> ! {
    let program_path = program.as_path().display().to_string();
    let program = CString::new(program.as_path().as_os_str().as_bytes())
        .unwrap_or_else(|err| panic!("invalid system bubblewrap path: {err}"));
    let cstrings = argv_to_cstrings(argv);
    let mut argv_ptrs: Vec<*const c_char> = cstrings
        .iter()
        .map(CString::as_c_str)
        .map(CStr::as_ptr)
        .collect();
    argv_ptrs.push(std::ptr::null());

    // SAFETY: `program` and every entry in `argv_ptrs` are valid C strings for
    // the duration of the call. On success `execv` does not return.
    unsafe {
        libc::execv(program.as_ptr(), argv_ptrs.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    panic!("failed to exec system bubblewrap {program_path}: {err}");
}

#[cfg(test)]
#[path = "launcher_tests.rs"]
mod tests;
