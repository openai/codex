use clap::Parser;
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;

use crate::bwrap::BwrapNetworkMode;
use crate::bwrap::BwrapOptions;
use crate::bwrap::WSL_INTEROP_DIR;
use crate::bwrap::WSLG_DISTRO_ROOT;
use crate::bwrap::create_bwrap_command_args;
use crate::launcher::exec_bwrap;
use crate::launcher::initialize_bwrap_launcher;
use crate::launcher::preferred_bwrap_supports_argv0;
use crate::managed_tcp::Relay;
use crate::proxy_routing::HostProxyBridge;
use crate::proxy_routing::activate_proxy_routes_in_netns;
use crate::proxy_routing::prepare_host_proxy_route_spec;
use crate::proxy_routing::start_host_proxy_bridges;
use crate::seccomp::ProxyRouting;
use crate::seccomp::apply_sandbox_policies_to_current_thread;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::FileSystemAccessMode;
use codex_protocol::protocol::FileSystemPath;
use codex_protocol::protocol::FileSystemSandboxEntry;
use codex_protocol::protocol::FileSystemSandboxPolicy;
use codex_protocol::protocol::FileSystemSpecialPath;
use codex_protocol::protocol::NetworkSandboxPolicy;
use codex_sandboxing::linux::CODEX_LINUX_SANDBOX_ARG0;

static BWRAP_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static PENDING_FORWARDED_SIGNAL: AtomicI32 = AtomicI32::new(0);

const FORWARDED_SIGNALS: &[libc::c_int] =
    &[libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];
const SYNTHETIC_MOUNT_MARKER_SYNTHETIC: &[u8] = b"synthetic\n";
const SYNTHETIC_MOUNT_MARKER_EXISTING: &[u8] = b"existing\n";
const FIRST_NON_STDIO_FD: i64 = (libc::STDERR_FILENO + 1) as i64;

#[derive(Debug)]
struct SyntheticMountTargetRegistration {
    target: crate::bwrap::SyntheticMountTarget,
    marker_file: PathBuf,
    marker_dir: PathBuf,
}

#[derive(Debug, Parser)]
/// CLI surface for the Linux sandbox helper.
///
/// Uses bubblewrap for filesystem isolation and seccomp for syscall filtering.
pub struct LinuxSandboxCommand {
    /// It is possible that the cwd used in the context of the sandbox policy
    /// is different from the cwd of the process to spawn.
    #[arg(long = "sandbox-policy-cwd")]
    pub sandbox_policy_cwd: PathBuf,

    /// The logical working directory for the command being sandboxed.
    ///
    /// This can intentionally differ from `sandbox_policy_cwd` when the
    /// command runs from a symlinked alias of the policy workspace. Keep it
    /// explicit so bubblewrap can preserve the caller's logical cwd when that
    /// alias would otherwise disappear inside the sandbox namespace.
    #[arg(long = "command-cwd", hide = true)]
    pub command_cwd: Option<PathBuf>,

    /// Device and inode of the cwd used to bind a relative TMPDIR.
    #[arg(long, hide = true, requires = "command_cwd")]
    pub expected_cwd_identity: Option<String>,

    /// Canonical runtime permissions for the command.
    #[arg(
        long = "permission-profile",
        hide = true,
        value_parser = parse_permission_profile
    )]
    pub(crate) permission_profile: Option<LinuxLaunchPermissions>,

    /// Verify the resolved helper mounts after constructing the real launch plan.
    #[arg(long, hide = true, conflicts_with_all = ["use_legacy_landlock", "apply_seccomp_then_exec"])]
    expected_helper_mounts: Option<String>,

    /// Request legacy Landlock mode. Bubblewrap is the default.
    #[arg(long = "use-legacy-landlock", hide = true, default_value_t = false)]
    pub use_legacy_landlock: bool,

    /// Internal: apply seccomp and `no_new_privs` in the already-sandboxed
    /// process, then exec the user command.
    ///
    /// This exists so we can run bubblewrap first (which may rely on setuid)
    /// and only tighten with seccomp after the filesystem view is established.
    #[arg(long = "apply-seccomp-then-exec", hide = true, default_value_t = false)]
    pub apply_seccomp_then_exec: bool,

    /// Pin the inner helper when possible. The executor supplies its startup path for fallback.
    #[arg(
        long,
        value_name = "PATH",
        hide = true,
        conflicts_with = "apply_seccomp_then_exec"
    )]
    pin_inner_helper_with_fallback: Option<PathBuf>,

    #[arg(long, hide = true, requires = "pin_inner_helper_with_fallback", value_parser = clap::value_parser!(i32).range(FIRST_NON_STDIO_FD..))]
    bundled_bwrap_fd: Option<i32>,

    /// Sealing was unsupported, so the installed bundle may be used.
    #[arg(
        long,
        hide = true,
        requires = "pin_inner_helper_with_fallback",
        conflicts_with = "bundled_bwrap_fd"
    )]
    allow_unsealed_bwrap: bool,

    /// Nonblocking executor socket for the selected inner route.
    #[arg(long, hide = true, requires = "pin_inner_helper_with_fallback", value_parser = clap::value_parser!(i32).range(3..))]
    inner_route_fd: Option<i32>,

    /// The retained bundled bwrap failed digest verification.
    #[arg(
        long,
        hide = true,
        requires = "pin_inner_helper_with_fallback",
        conflicts_with_all = ["bundled_bwrap_fd", "allow_unsealed_bwrap"]
    )]
    bundled_bwrap_rejected: bool,

    #[arg(long, hide = true, requires = "apply_seccomp_then_exec", value_parser = clap::value_parser!(i32).range(FIRST_NON_STDIO_FD..))]
    inner_exe_fd: Option<i32>,

    /// Unread /proc/self/statm for Bubblewrap and each of its supervisors.
    #[arg(long = "launcher-statm-fd", hide = true, requires = "apply_seccomp_then_exec", value_parser = clap::value_parser!(i32).range(FIRST_NON_STDIO_FD..))]
    launcher_statm_fds: Vec<i32>,

    /// Effective managed-network policy prepared for this command launch.
    #[arg(
        long,
        hide = true,
        value_parser = parse_managed_network
    )]
    pub managed_network: Option<ManagedNetworkSandboxContext>,

    /// Internal route spec used for managed proxy routing in bwrap mode.
    #[arg(long = "proxy-route-spec", hide = true)]
    pub proxy_route_spec: Option<String>,

    /// Transparently route outbound TCP through the managed SOCKS proxy.
    #[arg(long)]
    pub transparent_tcp: bool,

    /// Private TUN and resolver handoff from the trusted outer helper.
    #[arg(long, hide = true, value_delimiter = ',')]
    transparent_tcp_fd: Vec<std::os::fd::RawFd>,

    /// Inherited fallback mounts that must be authenticated before sandboxed code runs.
    #[arg(long = "verify-fd-mount", hide = true)]
    pub verify_fd_mounts: Vec<String>,

    /// Sealed command environment applied only inside the sandbox.
    #[arg(long, hide = true)]
    credential_file_command_env_fd: Option<i32>,

    /// Parallel lists of original descriptors, sealed replacement descriptors and paths.
    #[arg(long, hide = true, requires = "credential_file_path")]
    credential_file_source_fd: Vec<i32>,
    #[arg(long, hide = true, requires = "credential_file_path")]
    credential_file_masked_fd: Vec<i32>,
    #[arg(long, hide = true, conflicts_with_all = [
        "apply_seccomp_then_exec", "use_legacy_landlock", "no_proc", "inherit_pid_namespace", "transparent_tcp"
    ])]
    credential_file_path: Vec<PathBuf>,

    /// Require procfs views in the completed namespace to refer to its own PID namespace.
    #[arg(long, hide = true, requires = "apply_seccomp_then_exec", conflicts_with_all = ["verify_fd_mounts", "transparent_tcp"])]
    verify_credential_procfs: bool,

    /// When set, skip mounting a fresh `/proc` even though PID isolation is
    /// still enabled. This is primarily intended for restrictive container
    /// environments that deny `--proc /proc`.
    #[arg(long = "no-proc", default_value_t = false)]
    pub no_proc: bool,

    /// Reuse the caller's PID namespace and `/proc` together.
    /// Only trusted executor startup may select this mode.
    #[arg(long = "inherit-pid-namespace", hide = true)]
    pub inherit_pid_namespace: bool,

    /// Full command args to run under the Linux sandbox helper.
    #[arg(trailing_var_arg = true)]
    pub command: Vec<String>,
}

/// Entry point for the Linux sandbox helper.
///
/// The sequence is:
/// 1. When needed, wrap the command with bubblewrap to construct the
///    filesystem view.
/// 2. Apply in-process restrictions (no_new_privs + seccomp).
/// 3. `execvp` into the final command.
pub fn run_main() -> ! {
    let caller_pid = unsafe { libc::getppid() };
    crate::tcp_net_setup::dispatch();
    let LinuxSandboxCommand {
        sandbox_policy_cwd,
        command_cwd,
        expected_cwd_identity,
        permission_profile,
        expected_helper_mounts,
        use_legacy_landlock,
        apply_seccomp_then_exec,
        launcher_statm_fds,
        managed_network,
        proxy_route_spec,
        transparent_tcp,
        transparent_tcp_fd,
        pin_inner_helper_with_fallback,
        bundled_bwrap_fd,
        allow_unsealed_bwrap,
        inner_route_fd,
        bundled_bwrap_rejected,
        inner_exe_fd,
        verify_fd_mounts,
        credential_file_source_fd,
        credential_file_masked_fd,
        credential_file_path,
        verify_credential_procfs,
        credential_file_command_env_fd,
        no_proc,
        inherit_pid_namespace,
        command,
    } = LinuxSandboxCommand::parse();
    if inner_route_fd.is_some() && inner_route_fd == bundled_bwrap_fd {
        panic!("inner route socket and bundled bubblewrap require distinct descriptors");
    }
    let route_socket = inner_route_fd.and_then(|fd| match crate::fd_mount::take_attachment(fd) {
        Ok(file) => Some(std::os::unix::net::UnixStream::from(
            std::os::fd::OwnedFd::from(file),
        )),
        Err(err) if err.raw_os_error() == Some(libc::EBADF) => None,
        Err(err) => exit_with_bwrap_build_error(err.into()),
    });
    let bundled = bundled_bwrap_fd.map(|fd| {
        crate::fd_mount::take_attachment(fd)
            .unwrap_or_else(|err| exit_with_bwrap_build_error(err.into()))
    });
    if let Some(fd) = inner_exe_fd {
        close_fd_or_panic(fd, "close inner sandbox executable");
    }
    // Check the directory we actually entered, both on helper startup and
    // after bubblewrap switches mounts. A rename can keep the inode but
    // change where ".." leads, while a replacement can keep the same name.
    if let Some(expected) = &expected_cwd_identity {
        let actual =
            fs::metadata(".").unwrap_or_else(|err| exit_with_bwrap_build_error(err.into()));
        let path =
            std::env::current_dir().unwrap_or_else(|err| exit_with_bwrap_build_error(err.into()));
        if Some(path.as_path()) != command_cwd.as_deref()
            || *expected != format!("{}:{}", actual.dev(), actual.ino())
        {
            eprintln!("working directory changed after resolving relative TMPDIR");
            std::process::exit(1);
        }
    }
    let allow_network_for_proxy = managed_network.is_some();
    let routing = if transparent_tcp {
        ProxyRouting::TransparentTcp
    } else {
        ProxyRouting::Explicit
    };
    if transparent_tcp && (!allow_network_for_proxy || use_legacy_landlock || no_proc) {
        panic!("transparent TCP requires managed networking, bubblewrap, and procfs");
    }
    if transparent_tcp_fd.is_empty() == (transparent_tcp && apply_seccomp_then_exec) {
        panic!("invalid transparent TCP namespace handoff");
    }

    if command.is_empty() {
        panic!("No command specified to execute.");
    }
    if !apply_seccomp_then_exec && !verify_fd_mounts.is_empty() {
        panic!("--verify-fd-mount is only supported in the inner sandbox stage");
    }
    ensure_inner_stage_mode_is_valid(apply_seccomp_then_exec, use_legacy_landlock);
    if verify_credential_procfs {
        crate::credential_file::verify_procfs()
            .unwrap_or_else(|err| panic!("unsafe credential procfs: {err}"));
    }
    let (permission_profile, implicit_tmpdir_root) = permission_profile
        .map(|launch| (launch.profile, launch.implicit_tmpdir_root))
        .unzip();
    let implicit_tmpdir_root = implicit_tmpdir_root.flatten();
    let EffectivePermissions {
        permission_profile,
        file_system_sandbox_policy,
        network_sandbox_policy,
    } = resolve_permission_profile(permission_profile).unwrap_or_else(|err| panic!("{err}"));
    ensure_legacy_landlock_mode_supports_policy(use_legacy_landlock, &file_system_sandbox_policy);

    if credential_file_command_env_fd.is_some()
        != (!credential_file_path.is_empty() || verify_credential_procfs)
    {
        panic!("credential projection requires a sealed command environment");
    }
    let mut command_env = credential_file_command_env_fd.map(|fd| {
        if credential_file_source_fd.contains(&fd) || credential_file_masked_fd.contains(&fd) {
            panic!("invalid credential environment handoff");
        }
        crate::credential_file_env::claim(fd)
            .unwrap_or_else(|_| panic!("invalid protected command environment"))
    });
    let projection = (!credential_file_path.is_empty()).then(|| {
        if file_system_sandbox_policy.has_full_disk_write_access() {
            panic!("credential files require a read-only root");
        }
        crate::credential_file::Projection::prepare(
            credential_file_path,
            credential_file_source_fd,
            credential_file_masked_fd,
            command_env
                .take()
                .unwrap_or_else(|| panic!("missing protected command environment")),
            &file_system_sandbox_policy,
            &sandbox_policy_cwd,
        )
        .unwrap_or_else(|err| panic!("cannot prepare credential files: {err}"))
    });

    // Inner stage: apply seccomp/no_new_privs after bubblewrap has already
    // established the filesystem view.
    if apply_seccomp_then_exec {
        if !launcher_statm_fds.is_empty() {
            // An AppArmor profile change on exec can clear bwrap's parent-death signal.
            // Restore it on PID 1 before starting any workers or the command.
            kill_on_parent_death(caller_pid);
        }
        // PID 1 sees PPID zero even after reparenting. Linux drops the launcher's
        // address space before reparenting, so statm starts with 0 or fails to read.
        for fd in launcher_statm_fds {
            let mut statm = crate::fd_mount::take_attachment(fd)
                .unwrap_or_else(|err| exit_with_bwrap_build_error(err.into()));
            let mut size = [0];
            let err = match statm.read_exact(&mut size).map(|()| size[0]) {
                Ok(b'1'..=b'9') => continue,
                // A stopped launcher is either a zombie or has already been reaped.
                Ok(b'0') => std::process::exit(128 + libc::SIGKILL),
                Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                    std::process::exit(128 + libc::SIGKILL);
                }
                Ok(_) => std::io::Error::other("invalid statm size"),
                Err(err) => err,
            };
            eprintln!("failed to read launcher statm: {err}");
            std::process::exit(1);
        }
        if let Err(err) = crate::fd_mount::verify_fd_mounts(&verify_fd_mounts) {
            panic!("failed to verify descriptor-backed bubblewrap mount: {err}");
        }

        let caps = rustix::thread::capabilities(None)
            .unwrap_or_else(|err| panic!("failed to verify Linux sandbox capabilities: {err}"));
        if !caps.effective.is_empty() || !caps.permitted.is_empty() {
            panic!("Linux sandbox retained effective or permitted capabilities");
        }

        // Close the carrier before claiming any proxy control descriptors.
        let child_environment = command_env.map(|file| {
            crate::credential_file_env::read(file)
                .unwrap_or_else(|_| panic!("invalid protected command environment"))
        });
        let (socks_bridge, proxy_routing) = if let Some(context) = &managed_network {
            let spec = proxy_route_spec
                .as_deref()
                .unwrap_or_else(|| panic!("managed proxy mode requires --proxy-route-spec"));
            let socks_bridge = activate_proxy_routes_in_netns(spec, context)
                .unwrap_or_else(|err| panic!("error activating Linux proxy routing bridge: {err}"));
            // An older controller can require managed networking without supplying any grants.
            // Keep that context so seccomp denies network access even under a full-access profile.
            let use_proxy_seccomp = context.allow_local_binding
                || !context.loopback_ports.is_empty()
                || context.dangerously_allow_all_unix_sockets;
            (socks_bridge, use_proxy_seccomp.then_some(routing))
        } else {
            (None, None)
        };
        if let Err(e) = apply_sandbox_policies_to_current_thread(
            &file_system_sandbox_policy,
            network_sandbox_policy,
            &sandbox_policy_cwd,
            /*apply_landlock_fs*/ false,
            managed_network.as_ref(),
            proxy_routing,
        ) {
            panic!("error applying Linux sandbox restrictions: {e:?}");
        }

        // Keep the TUN and resolver descriptors in the reaper. Start networking
        // threads only after the single-threaded workload fork.
        let transport = transparent_tcp.then(|| {
            Relay::prepare(transparent_tcp_fd, socks_bridge)
                .unwrap_or_else(|err| panic!("failed to prepare transparent TCP: {err}"))
        });
        if inner_exe_fd.is_some() || (transparent_tcp && inherit_pid_namespace) {
            // Keep the pinned executable and relay descriptors private through /proc/<pid>.
            codex_process_hardening::disable_process_dumping()
                .unwrap_or_else(|err| panic!("failed to protect the sandbox supervisor: {err}"));
        }
        let supervisor_pid = unsafe { libc::getpid() };
        let signal_mask = ForwardedSignalMask::block();
        let command_pid = unsafe { libc::fork() };
        if command_pid < 0 {
            let err = std::io::Error::last_os_error();
            panic!("failed to fork sandboxed command: {err}");
        }

        if command_pid == 0 {
            if transparent_tcp && inherit_pid_namespace {
                kill_on_parent_death(supervisor_pid);
            }
            if let Some((relay, mut reader)) = transport {
                drop(relay);
                reader
                    .read_exact(&mut [0])
                    .unwrap_or_else(|err| panic!("transparent TCP relay failed to start: {err}"));
            }
            reset_forwarded_signal_handlers_to_default();
            signal_mask.restore();
            if let Some(environment) = child_environment {
                crate::credential_file_env::exec(command, environment);
            }
            exec_or_panic(command);
        }

        if inherit_pid_namespace && let Some((relay, reader)) = transport {
            drop(reader);
            // Bubblewrap starts a new session. Give the workload its own group
            // within it so relay failure can kill the group while we stay alive
            // to reap the command. The child is still waiting for relay readiness.
            if unsafe { libc::setpgid(command_pid, command_pid) } < 0 {
                let err = std::io::Error::last_os_error();
                panic!("failed to set transparent TCP workload process group: {err}");
            }
            let signal_forwarders = install_bwrap_signal_forwarders(command_pid);
            let relay_pid = unsafe { libc::fork() };
            if relay_pid < 0 {
                let err = std::io::Error::last_os_error();
                panic!("failed to fork transparent TCP relay: {err}");
            }
            if relay_pid == 0 {
                reset_forwarded_signal_handlers_to_default();
                kill_on_parent_death(supervisor_pid);
                signal_mask.restore();
                relay
                    .serve()
                    .unwrap_or_else(|err| panic!("failed to start transparent TCP relay: {err}"));
                loop {
                    std::thread::park();
                }
            }
            // The supervisor must release its copies of the TUN and readiness
            // writer so early relay failure also closes the startup pipe.
            drop(relay);
            signal_mask.restore();
            let (pid, status) = wait_for_child(/*pid*/ -1);
            let exit_signal_mask = ForwardedSignalMask::block();
            if pid == relay_pid {
                eprintln!("transparent TCP relay exited before the command");
                send_signal_to_bwrap_child(command_pid, libc::SIGKILL);
                wait_for_child(command_pid);
            } else {
                debug_assert_eq!(pid, command_pid);
                unsafe { libc::kill(relay_pid, libc::SIGKILL) };
                wait_for_child(relay_pid);
            }
            signal_forwarders.restore();
            exit_signal_mask.restore();
            exit_with_wait_status(status);
        }

        let signal_forwarders = install_bwrap_signal_forwarders(command_pid);
        if let Some((relay, reader)) = transport {
            drop(reader);
            relay
                .serve()
                .unwrap_or_else(|err| panic!("failed to start transparent TCP relay: {err}"));
        }
        signal_mask.restore();
        loop {
            let (reaped_pid, status) = wait_for_child(/*pid*/ -1);
            if reaped_pid == command_pid {
                let exit_signal_mask = ForwardedSignalMask::block();
                signal_forwarders.restore();
                exit_signal_mask.restore();
                exit_with_wait_status(status);
            }
        }
    }

    if file_system_sandbox_policy.has_full_disk_write_access() && !allow_network_for_proxy {
        if let Err(e) = apply_sandbox_policies_to_current_thread(
            &file_system_sandbox_policy,
            network_sandbox_policy,
            &sandbox_policy_cwd,
            /*apply_landlock_fs*/ false,
            managed_network.as_ref(),
            /*proxy_routing*/ None,
        ) {
            panic!("error applying Linux sandbox restrictions: {e:?}");
        }
        exec_or_panic(command);
    }

    if !use_legacy_landlock {
        // Outer stage: bubblewrap first, then re-enter this binary in the
        // sandboxed environment to apply seccomp. This path never falls back
        // to legacy Landlock on failure.
        let (proxy_route_spec, proxy_bridges) = if let Some(context) = &managed_network {
            let (proxy_route_spec, bridges) = prepare_host_proxy_route_spec(context, routing)
                .unwrap_or_else(|err| panic!("failed to prepare host proxy routing bridge: {err}"));
            (Some(proxy_route_spec), bridges)
        } else {
            (None, Vec::new())
        };
        let options = BwrapOptions {
            expected_helper_mounts: expected_helper_mounts.as_deref(),
            require_command_cwd: expected_cwd_identity.is_some(),
            implicit_tmpdir_root: implicit_tmpdir_root.as_deref(),
            mount_proc: !no_proc && !inherit_pid_namespace,
            inherit_pid_namespace,
            network_mode: if transparent_tcp {
                BwrapNetworkMode::PreparedProxy
            } else {
                bwrap_network_mode(network_sandbox_policy, allow_network_for_proxy)
            },
            mask_wsl_interop: !file_system_sandbox_policy.has_full_disk_write_access()
                && Path::new(WSL_INTEROP_DIR).is_dir(),
            mask_wslg_distro: (!file_system_sandbox_policy.has_full_disk_write_access()
                || !file_system_sandbox_policy
                    .get_unreadable_globs_with_cwd(&sandbox_policy_cwd)
                    .is_empty())
                && crate::wslg::is_duplicate_root(Path::new(WSLG_DISTRO_ROOT))
                    .unwrap_or_else(|err| exit_with_bwrap_build_error(err.into())),
            ..Default::default()
        };
        if options.mask_wslg_distro
            && let Some(executable) = command
                .first()
                .filter(|executable| executable.contains('/'))
        {
            let executable = command_cwd
                .as_deref()
                .unwrap_or(&sandbox_policy_cwd)
                .join(executable);
            crate::wslg::ensure_supported_path(&executable)
                .unwrap_or_else(|err| exit_with_bwrap_build_error(err));
        }
        let pin_helper = pin_inner_helper_with_fallback.is_some();
        let program = pin_inner_helper_with_fallback.unwrap_or_else(|| {
            std::env::current_exe()
                .unwrap_or_else(|err| panic!("failed to resolve current executable path: {err}"))
        });
        let mut inner = build_inner_seccomp_command(InnerSeccompCommandArgs {
            program: &program,
            sandbox_policy_cwd: &sandbox_policy_cwd,
            command_cwd: command_cwd.as_deref(),
            permission_profile: &permission_profile,
            managed_network,
            proxy_route_spec,
            command,
        });
        if let Some(expected) = expected_cwd_identity {
            inner.insert(1, format!("--expected-cwd-identity={expected}"));
        }
        if transparent_tcp && inherit_pid_namespace {
            inner.insert(1, "--inherit-pid-namespace".to_string());
        }
        run_bwrap_with_proc_fallback(
            caller_pid,
            &sandbox_policy_cwd,
            command_cwd.as_deref(),
            &file_system_sandbox_policy,
            options,
            InnerLaunch {
                command: inner,
                pin_helper,
                bundled,
                allow_unsealed_bwrap,
                bundled_bwrap_rejected,
                projection,
                route_report: route_socket.map(|socket| (socket, program)),
            },
            proxy_bridges,
        );
    }

    // Legacy pipeline: apply in-process restrictions without bubblewrap.
    if let Err(e) = apply_sandbox_policies_to_current_thread(
        &file_system_sandbox_policy,
        network_sandbox_policy,
        &sandbox_policy_cwd,
        /*apply_landlock_fs*/ true,
        managed_network.as_ref(),
        /*proxy_routing*/ None,
    ) {
        panic!("error applying legacy Linux sandbox restrictions: {e:?}");
    }
    exec_or_panic(command);
}

#[derive(Debug, Clone)]
struct EffectivePermissions {
    permission_profile: PermissionProfile,
    file_system_sandbox_policy: FileSystemSandboxPolicy,
    network_sandbox_policy: NetworkSandboxPolicy,
}

#[derive(Debug, PartialEq, Eq)]
enum ResolvePermissionProfileError {
    MissingConfiguration,
}

impl fmt::Display for ResolvePermissionProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingConfiguration => write!(f, "missing permission profile configuration"),
        }
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
pub(crate) struct LinuxLaunchPermissions {
    #[serde(default, rename = "ambient_tmpdir")]
    pub(crate) implicit_tmpdir_root: Option<codex_utils_absolute_path::AbsolutePathBuf>,
    #[serde(flatten)]
    pub(crate) profile: PermissionProfile,
}

fn parse_permission_profile(value: &str) -> std::result::Result<LinuxLaunchPermissions, String> {
    serde_json::from_str(value).map_err(|err| format!("invalid permission profile JSON: {err}"))
}

fn parse_managed_network(value: &str) -> std::result::Result<ManagedNetworkSandboxContext, String> {
    serde_json::from_str(value)
        .map_err(|err| format!("invalid managed network context JSON: {err}"))
}

fn resolve_permission_profile(
    permission_profile: Option<PermissionProfile>,
) -> Result<EffectivePermissions, ResolvePermissionProfileError> {
    let permission_profile =
        permission_profile.ok_or(ResolvePermissionProfileError::MissingConfiguration)?;
    let (file_system_sandbox_policy, network_sandbox_policy) =
        permission_profile.to_runtime_permissions();
    Ok(EffectivePermissions {
        permission_profile,
        file_system_sandbox_policy,
        network_sandbox_policy,
    })
}

fn ensure_inner_stage_mode_is_valid(apply_seccomp_then_exec: bool, use_legacy_landlock: bool) {
    if apply_seccomp_then_exec && use_legacy_landlock {
        panic!("--apply-seccomp-then-exec is incompatible with --use-legacy-landlock");
    }
}

fn ensure_legacy_landlock_mode_supports_policy(
    use_legacy_landlock: bool,
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
) {
    if use_legacy_landlock && !file_system_sandbox_policy.has_full_disk_write_access() {
        panic!("filesystem-restricted execution requires bubblewrap to isolate app-server sockets");
    }
}

struct InnerLaunch {
    command: Vec<String>,
    pin_helper: bool,
    bundled: Option<fs::File>,
    allow_unsealed_bwrap: bool,
    bundled_bwrap_rejected: bool,
    projection: Option<crate::credential_file::Projection>,
    route_report: Option<(std::os::unix::net::UnixStream, PathBuf)>,
}

fn run_bwrap_with_proc_fallback(
    caller_pid: libc::pid_t,
    sandbox_policy_cwd: &Path,
    command_cwd: Option<&Path>,
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
    mut options: BwrapOptions<'_>,
    inner: InnerLaunch,
    proxy_bridges: Vec<HostProxyBridge>,
) -> ! {
    let mut projection = inner.projection;
    let transparent_tcp = options.network_mode == BwrapNetworkMode::PreparedProxy;
    let command_cwd = command_cwd.unwrap_or(sandbox_policy_cwd);

    // An inherited SIG_IGN would auto-reap bubblewrap before we can collect
    // its exit status. The preflight also waits for its own bubblewrap child.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        panic!(
            "failed to reset SIGCHLD: {}",
            std::io::Error::last_os_error()
        );
    }

    // Select before the preflight, whose synthetic policy omits writable roots.
    let system_bwrap = initialize_bwrap_launcher(
        file_system_sandbox_policy,
        sandbox_policy_cwd,
        transparent_tcp,
        inner.bundled,
        inner.pin_helper && !inner.allow_unsealed_bwrap,
        inner.bundled_bwrap_rejected,
        if projection.is_some() {
            // Legacy verification cannot authenticate siblings covered by later policy masks.
            crate::launcher::FdMountSupport::RequireNative
        } else {
            crate::launcher::FdMountSupport::AllowLegacy
        },
    );

    // Transparent TCP with PID isolation requires a fresh procfs. With PID
    // inheritance it uses the policy's existing procfs view. Relay readiness
    // verifies that socket identities are visible before the command starts.
    if !transparent_tcp
        && projection.is_none()
        && options.mount_proc
        && !preflight_proc_mount_support(options)
            .unwrap_or_else(|err| exit_with_bwrap_build_error(err))
    {
        // Keep the retry silent so sandbox-internal diagnostics do not leak into the
        // child process stderr stream.
        options.mount_proc = false;
    }

    let mut replanned = false;
    let mut bwrap_args = loop {
        let mut bwrap_args = build_bwrap_argv(
            inner.command.clone(),
            file_system_sandbox_policy,
            sandbox_policy_cwd,
            command_cwd,
            options,
        )
        .unwrap_or_else(|err| exit_with_bwrap_build_error(err));
        if matches!(
            options.network_mode,
            BwrapNetworkMode::ProxyOnly | BwrapNetworkMode::PreparedProxy
        ) && bwrap_args.synthetic_mount_targets.is_empty()
        {
            // The caller can exit during the procfs probe, even when no ports were
            // granted and there are no bridges to supervise.
            kill_on_parent_death(caller_pid);
        }
        let targets = std::mem::take(&mut bwrap_args.synthetic_mount_targets);
        // Consume the original files once, after revalidation and before any marker or fork.
        let mut finalize = || {
            if let Some(projection) = projection.take() {
                projection
                    .apply(&mut bwrap_args)
                    .unwrap_or_else(|err| panic!("cannot mount credential files: {err}"));
            }
        };
        if targets.is_empty() && proxy_bridges.is_empty() {
            finalize();
            break bwrap_args;
        }
        // Register before either fork so markers name the PID the caller will reap.
        let mask = ForwardedSignalMask::block();
        match register_after_validation(&targets, finalize) {
            Ok(registrations) => {
                break start_bwrap_supervisors(
                    bwrap_args,
                    proxy_bridges,
                    registrations,
                    mask,
                    options,
                );
            }
            Err(err) if replanned => exit_with_bwrap_build_error(err),
            Err(_) => mask.restore(),
        }
        replanned = true;
    };
    track_launcher(&mut bwrap_args, options);
    if transparent_tcp {
        crate::tcp_net_setup::mount_resolver(
            &mut bwrap_args,
            file_system_sandbox_policy,
            sandbox_policy_cwd,
        )
        .unwrap_or_else(|err| panic!("failed to prepare transparent TCP namespace: {err}"));
    }
    let pinned = inner.pin_helper
        && crate::inner_exe::pin_if_visible(&mut bwrap_args)
            .unwrap_or_else(|err| exit_with_bwrap_build_error(err.into()));
    if !pinned {
        apply_inner_command_argv0(&mut bwrap_args.args);
    }
    if let Some((mut socket, install_path)) = inner.route_report {
        use std::io::Write;
        // Report the final launch only. Each byte is independently countable.
        let route = inner_route_marker(
            pinned.then_some(install_path.as_path()),
            system_bwrap.is_some(),
        );
        if let Some(candidate) = system_bwrap {
            let host_access = match candidate.host_modifiable() {
                Ok(true) => b'W',
                Ok(false) => b'S',
                Err(_) => b'U',
            };
            let _ = socket.write(&[route, host_access]);
        } else {
            let _ = socket.write(&[route]);
        }
    }
    exec_bwrap(bwrap_args.args, bwrap_args.preserved_files, transparent_tcp);
}

fn inner_route_marker(fd_install_path: Option<&Path>, system_bwrap: bool) -> u8 {
    let Some(path) = fd_install_path else {
        return b'P';
    };
    if system_bwrap {
        let changed = match path.metadata() {
            Ok(installed) => fs::metadata("/proc/self/exe").is_ok_and(|running| {
                (installed.dev(), installed.ino()) != (running.dev(), running.ino())
            }),
            Err(err) => matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ),
        };
        if changed {
            return b'R';
        }
    }
    b'F'
}

fn bwrap_network_mode(
    network_sandbox_policy: NetworkSandboxPolicy,
    allow_network_for_proxy: bool,
) -> BwrapNetworkMode {
    if allow_network_for_proxy {
        BwrapNetworkMode::ProxyOnly
    } else if network_sandbox_policy.is_enabled() {
        BwrapNetworkMode::FullAccess
    } else {
        BwrapNetworkMode::Isolated
    }
}

fn build_bwrap_argv(
    inner: Vec<String>,
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
    command_cwd: &Path,
    options: BwrapOptions<'_>,
) -> CodexResult<crate::bwrap::BwrapArgs> {
    let bwrap_args = create_bwrap_command_args(
        inner,
        file_system_sandbox_policy,
        sandbox_policy_cwd,
        command_cwd,
        options,
    )?;

    let mut argv = vec!["bwrap".to_string()];
    argv.extend(bwrap_args.args);
    Ok(crate::bwrap::BwrapArgs {
        args: argv,
        ..bwrap_args
    })
}

fn exit_with_bwrap_build_error(err: codex_protocol::error::CodexErr) -> ! {
    eprintln!("error building bubblewrap command: {err}");
    std::process::exit(1);
}

fn apply_inner_command_argv0(argv: &mut Vec<String>) {
    apply_inner_command_argv0_for_launcher(
        argv,
        preferred_bwrap_supports_argv0(),
        current_process_argv0(),
    );
}

fn bwrap_command_separator(argv: &[String]) -> usize {
    argv.iter()
        .position(|arg| arg == "--")
        .unwrap_or_else(|| panic!("bubblewrap argv is missing command separator '--'"))
}

fn apply_inner_command_argv0_for_launcher(
    argv: &mut Vec<String>,
    supports_argv0: bool,
    argv0_fallback_command: String,
) {
    let command_separator_index = bwrap_command_separator(argv);

    if supports_argv0 {
        argv.splice(
            command_separator_index..command_separator_index,
            ["--argv0".to_string(), CODEX_LINUX_SANDBOX_ARG0.to_string()],
        );
        return;
    }

    let command_index = command_separator_index + 1;
    let Some(command) = argv.get_mut(command_index) else {
        panic!("bubblewrap argv is missing inner command after '--'");
    };
    *command = argv0_fallback_command;
}

fn current_process_argv0() -> String {
    match std::env::args_os().next() {
        Some(argv0) => argv0.to_string_lossy().into_owned(),
        None => panic!("failed to resolve current process argv[0]"),
    }
}

fn preflight_proc_mount_support(options: BwrapOptions<'_>) -> CodexResult<bool> {
    let preflight_argv = build_preflight_bwrap_argv(options)?;
    let stderr = run_bwrap_in_child_capture_stderr(preflight_argv);
    Ok(!is_proc_mount_failure(stderr.as_str()))
}

fn build_preflight_bwrap_argv(options: BwrapOptions<'_>) -> CodexResult<crate::bwrap::BwrapArgs> {
    let file_system_sandbox_policy =
        FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Minimal,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        }]);
    let preflight_command = vec![resolve_true_command()];
    build_bwrap_argv(
        preflight_command,
        &file_system_sandbox_policy,
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            implicit_tmpdir_root: None,
            mount_proc: true,
            require_command_cwd: false,
            expected_helper_mounts: None,
            // The alias check must see the same WSL masks as the main sandbox.
            ..options
        },
    )
}

fn resolve_true_command() -> String {
    for candidate in ["/usr/bin/true", "/bin/true"] {
        if Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    "true".to_string()
}

// AppArmor can clear the parent-death signal on either exec. Pin each supervisor
// before it forks and Bubblewrap before exec so PID 1 can detect a missed Stop.
fn track_launcher(launch: &mut crate::bwrap::BwrapArgs, options: BwrapOptions<'_>) {
    if options.inherit_pid_namespace {
        return;
    }
    let statm = File::open("/proc/self/statm")
        .and_then(|file| crate::proxy_lifecycle::move_fd_above_stdio(file.into()))
        .unwrap_or_else(|err| {
            eprintln!("failed to open launcher statm: {err}");
            std::process::exit(1);
        });
    let command_index = bwrap_command_separator(&launch.args) + 1;
    launch.args.insert(
        command_index + 1,
        format!("--launcher-statm-fd={}", statm.as_raw_fd()),
    );
    launch.preserved_files.push(statm.into());
}

/// With both supervisors, the launcher runs `proxy supervisor -> mount cleanup supervisor -> bubblewrap`.
/// Each optional supervisor waits for its child. Separate descriptor tables
/// let mount cleanup proceed even when proxy connections exhaust theirs.
/// Returns only in the process that will exec bubblewrap.
fn start_bwrap_supervisors(
    mut bwrap_args: crate::bwrap::BwrapArgs,
    proxy_bridges: Vec<HostProxyBridge>,
    registrations: Vec<SyntheticMountTargetRegistration>,
    setup_signal_mask: ForwardedSignalMask,
    options: BwrapOptions<'_>,
) -> crate::bwrap::BwrapArgs {
    if !proxy_bridges.is_empty() {
        track_launcher(&mut bwrap_args, options);
        let child_pid = fork_supervised_child();
        if child_pid > 0 {
            drop(bwrap_args.preserved_files);
            // Bridge threads inherit the blocked signals. The supervising thread
            // receives cancellation and forwards it to the child.
            start_host_proxy_bridges(proxy_bridges);
            supervise_child(child_pid, &setup_signal_mask, || {});
        }
        bwrap_args.preserved_files.extend(
            proxy_bridges
                .into_iter()
                .map(HostProxyBridge::into_sandbox_control),
        );
    }

    if !registrations.is_empty() {
        track_launcher(&mut bwrap_args, options);
        let child_pid = fork_supervised_child();
        if child_pid > 0 {
            drop(bwrap_args.preserved_files);
            supervise_child(child_pid, &setup_signal_mask, || {
                cleanup_synthetic_mount_targets(&registrations);
            });
        }
    }
    setup_signal_mask.restore();
    bwrap_args
}

fn fork_supervised_child() -> libc::pid_t {
    let parent_pid = unsafe { libc::getpid() };
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        panic!("failed to fork for bubblewrap: {err}");
    }
    if pid == 0 {
        reset_forwarded_signal_handlers_to_default();
        let setpgid_res = unsafe { libc::setpgid(0, 0) };
        if setpgid_res < 0 {
            let err = std::io::Error::last_os_error();
            panic!("failed to place bubblewrap child in its own process group: {err}");
        }
        kill_on_parent_death(parent_pid);
    }
    pid
}

fn supervise_child(
    pid: libc::pid_t,
    setup_signal_mask: &ForwardedSignalMask,
    cleanup: impl FnOnce(),
) -> ! {
    let signal_forwarders = install_bwrap_signal_forwarders(pid);
    setup_signal_mask.restore();
    let (_, status) = wait_for_child(pid);
    let cleanup_signal_mask = ForwardedSignalMask::block();
    BWRAP_CHILD_PID.store(0, Ordering::SeqCst);
    cleanup();
    signal_forwarders.restore();
    cleanup_signal_mask.restore();
    exit_with_wait_status(status);
}

struct ForwardedSignalMask {
    previous: libc::sigset_t,
}

struct ForwardedSignalHandlers {
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

impl ForwardedSignalMask {
    fn block() -> Self {
        let mut blocked: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut previous: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut blocked);
            for signal in FORWARDED_SIGNALS {
                libc::sigaddset(&mut blocked, *signal);
            }
            if libc::sigprocmask(libc::SIG_BLOCK, &blocked, &mut previous) < 0 {
                let err = std::io::Error::last_os_error();
                panic!("failed to block bubblewrap forwarded signals: {err}");
            }
        }
        Self { previous }
    }

    fn restore(&self) {
        let mut restored = self.previous;
        unsafe {
            for signal in FORWARDED_SIGNALS {
                libc::sigdelset(&mut restored, *signal);
            }
            if libc::sigprocmask(libc::SIG_SETMASK, &restored, std::ptr::null_mut()) < 0 {
                let err = std::io::Error::last_os_error();
                panic!("failed to restore bubblewrap forwarded signals: {err}");
            }
        }
    }
}

fn kill_on_parent_death(parent_pid: libc::pid_t) {
    // Match bubblewrap's --die-with-parent even while the child has TERM blocked
    // for mount registration or cleanup.
    let res = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    if res < 0 {
        let err = std::io::Error::last_os_error();
        panic!("failed to set sandbox parent-death signal: {err}");
    }
    if unsafe { libc::getppid() } != parent_pid {
        unsafe {
            libc::raise(libc::SIGKILL);
        }
    }
}

impl ForwardedSignalHandlers {
    fn restore(self) {
        BWRAP_CHILD_PID.store(0, Ordering::SeqCst);
        PENDING_FORWARDED_SIGNAL.store(0, Ordering::SeqCst);
        for (signal, previous_action) in self.previous {
            unsafe {
                if libc::sigaction(signal, &previous_action, std::ptr::null_mut()) < 0 {
                    let err = std::io::Error::last_os_error();
                    panic!("failed to restore bubblewrap signal handler for {signal}: {err}");
                }
            }
        }
    }
}

fn install_bwrap_signal_forwarders(pid: libc::pid_t) -> ForwardedSignalHandlers {
    BWRAP_CHILD_PID.store(pid, Ordering::SeqCst);
    let mut previous = Vec::with_capacity(FORWARDED_SIGNALS.len());
    for signal in FORWARDED_SIGNALS {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut previous_action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = forward_signal_to_bwrap_child as *const () as libc::sighandler_t;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(*signal, &action, &mut previous_action) < 0 {
                let err = std::io::Error::last_os_error();
                panic!("failed to install bubblewrap signal forwarder for {signal}: {err}");
            }
        }
        previous.push((*signal, previous_action));
    }
    replay_pending_forwarded_signal(pid);
    ForwardedSignalHandlers { previous }
}

extern "C" fn forward_signal_to_bwrap_child(signal: libc::c_int) {
    PENDING_FORWARDED_SIGNAL.store(signal, Ordering::SeqCst);
    let pid = BWRAP_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        send_signal_to_bwrap_child(pid, signal);
    }
}

fn replay_pending_forwarded_signal(pid: libc::pid_t) {
    let signal = PENDING_FORWARDED_SIGNAL.swap(0, Ordering::SeqCst);
    if signal > 0 {
        send_signal_to_bwrap_child(pid, signal);
    }
}

fn send_signal_to_bwrap_child(pid: libc::pid_t, signal: libc::c_int) {
    unsafe {
        libc::kill(-pid, signal);
        libc::kill(pid, signal);
    }
}

fn reset_forwarded_signal_handlers_to_default() {
    for signal in FORWARDED_SIGNALS {
        unsafe {
            if libc::signal(*signal, libc::SIG_DFL) == libc::SIG_ERR {
                let err = std::io::Error::last_os_error();
                panic!("failed to reset bubblewrap signal handler for {signal}: {err}");
            }
        }
    }
}

fn wait_for_child(pid: libc::pid_t) -> (libc::pid_t, libc::c_int) {
    loop {
        let mut status: libc::c_int = 0;
        let wait_res = unsafe { libc::waitpid(pid, &mut status as *mut libc::c_int, 0) };
        if wait_res >= 0 {
            return (wait_res, status);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        panic!("waitpid failed for child {pid}: {err}");
    }
}

fn register_synthetic_mount_targets(
    targets: &[crate::bwrap::SyntheticMountTarget],
) -> CodexResult<Vec<SyntheticMountTargetRegistration>> {
    register_after_validation(targets, || {})
}

fn register_after_validation(
    targets: &[crate::bwrap::SyntheticMountTarget],
    finalize: impl FnOnce(),
) -> CodexResult<Vec<SyntheticMountTargetRegistration>> {
    if targets.is_empty() {
        finalize();
        return Ok(Vec::new());
    }
    with_synthetic_mount_registry_lock(|| {
        // Cleanup may have unlinked a bind source since planning. Replan before
        // publishing any markers so the missing path gets a synthetic mask.
        if targets
            .iter()
            .any(crate::bwrap::SyntheticMountTarget::file_bind_changed)
        {
            return Err(codex_protocol::error::CodexErr::Fatal(
                "read-only mount source changed during launch".into(),
            ));
        }
        finalize();
        let registrations = targets
            .iter()
            .map(|target| {
                let marker_dir = synthetic_mount_marker_dir(target.path());
                fs::create_dir_all(&marker_dir).unwrap_or_else(|err| {
                    panic!(
                        "failed to create synthetic bubblewrap mount marker directory {}: {err}",
                        marker_dir.display()
                    )
                });
                let target = if target.preserves_pre_existing_path()
                    && synthetic_mount_marker_dir_has_active_synthetic_owner(&marker_dir)
                {
                    match target.kind() {
                        crate::bwrap::SyntheticMountTargetKind::EmptyFile => {
                            crate::bwrap::SyntheticMountTarget::missing(target.path())
                        }
                        crate::bwrap::SyntheticMountTargetKind::EmptyDirectory => {
                            crate::bwrap::SyntheticMountTarget::missing_empty_directory(
                                target.path(),
                            )
                        }
                    }
                } else {
                    target.clone()
                };
                let marker_file = marker_dir.join(std::process::id().to_string());
                fs::write(&marker_file, synthetic_mount_marker_contents(&target)).unwrap_or_else(
                    |err| {
                        panic!(
                            "failed to register synthetic bubblewrap mount target {}: {err}",
                            target.path().display()
                        )
                    },
                );
                SyntheticMountTargetRegistration {
                    target,
                    marker_file,
                    marker_dir,
                }
            })
            .collect();
        Ok(registrations)
    })
}

fn synthetic_mount_marker_contents(target: &crate::bwrap::SyntheticMountTarget) -> &'static [u8] {
    if target.preserves_pre_existing_path() {
        SYNTHETIC_MOUNT_MARKER_EXISTING
    } else {
        SYNTHETIC_MOUNT_MARKER_SYNTHETIC
    }
}

fn synthetic_mount_marker_dir_has_active_synthetic_owner(marker_dir: &Path) -> bool {
    synthetic_mount_marker_dir_has_active_process_matching(marker_dir, |path| {
        match fs::read(path) {
            Ok(contents) => contents == SYNTHETIC_MOUNT_MARKER_SYNTHETIC,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => panic!(
                "failed to read synthetic bubblewrap mount marker {}: {err}",
                path.display()
            ),
        }
    })
}

fn synthetic_mount_marker_dir_has_active_process(marker_dir: &Path) -> bool {
    synthetic_mount_marker_dir_has_active_process_matching(marker_dir, |_| true)
}

fn synthetic_mount_marker_dir_has_active_process_matching(
    marker_dir: &Path,
    matches_marker: impl Fn(&Path) -> bool,
) -> bool {
    let entries = match fs::read_dir(marker_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(err) => panic!(
            "failed to read synthetic bubblewrap mount marker directory {}: {err}",
            marker_dir.display()
        ),
    };
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| {
            panic!(
                "failed to read synthetic bubblewrap mount marker in {}: {err}",
                marker_dir.display()
            )
        });
        let path = entry.path();
        let Some(pid) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        if !process_is_active(pid) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => panic!(
                    "failed to remove stale synthetic bubblewrap mount marker {}: {err}",
                    path.display()
                ),
            }
            continue;
        }
        let matches_marker = matches_marker(&path);
        if matches_marker {
            return true;
        }
    }
    false
}

fn cleanup_synthetic_mount_targets(targets: &[SyntheticMountTargetRegistration]) {
    with_synthetic_mount_registry_lock(|| {
        for target in targets.iter().rev() {
            match fs::remove_file(&target.marker_file) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => panic!(
                    "failed to unregister synthetic bubblewrap mount target {}: {err}",
                    target.target.path().display()
                ),
            }
        }

        for target in targets.iter().rev() {
            if synthetic_mount_marker_dir_has_active_process(&target.marker_dir) {
                continue;
            }
            remove_synthetic_mount_target(&target.target);
            match fs::remove_dir(&target.marker_dir) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) if err.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
                Err(err) => panic!(
                    "failed to remove synthetic bubblewrap mount marker directory {}: {err}",
                    target.marker_dir.display()
                ),
            }
        }
    });
}

fn remove_synthetic_mount_target(target: &crate::bwrap::SyntheticMountTarget) {
    let path = target.path();
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!(
            "failed to inspect synthetic bubblewrap mount target {}: {err}",
            path.display()
        ),
    };
    if !target.should_remove_after_bwrap(&metadata) {
        return;
    }
    match target.kind() {
        crate::bwrap::SyntheticMountTargetKind::EmptyFile => match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!(
                "failed to remove synthetic bubblewrap mount target {}: {err}",
                path.display()
            ),
        },
        crate::bwrap::SyntheticMountTargetKind::EmptyDirectory => match fs::remove_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) if err.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(err) => panic!(
                "failed to remove synthetic bubblewrap mount target {}: {err}",
                path.display()
            ),
        },
    }
}

fn process_is_active(pid: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    !matches!(err.raw_os_error(), Some(libc::ESRCH))
}

fn with_synthetic_mount_registry_lock<T>(f: impl FnOnce() -> T) -> T {
    let registry_root = synthetic_mount_registry_root();
    fs::create_dir_all(&registry_root).unwrap_or_else(|err| {
        panic!(
            "failed to create synthetic bubblewrap mount registry {}: {err}",
            registry_root.display()
        )
    });
    let lock_path = registry_root.join("lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap_or_else(|err| {
            panic!(
                "failed to open synthetic bubblewrap mount registry lock {}: {err}",
                lock_path.display()
            )
        });
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } < 0 {
        let err = std::io::Error::last_os_error();
        panic!(
            "failed to lock synthetic bubblewrap mount registry {}: {err}",
            lock_path.display()
        );
    }
    let result = f();
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) } < 0 {
        let err = std::io::Error::last_os_error();
        panic!(
            "failed to unlock synthetic bubblewrap mount registry {}: {err}",
            lock_path.display()
        );
    }
    result
}

fn synthetic_mount_marker_dir(path: &Path) -> PathBuf {
    synthetic_mount_registry_root().join(format!("{:016x}", hash_path(path)))
}

pub(crate) fn synthetic_mount_registry_root() -> PathBuf {
    static REGISTRY_ROOT: OnceLock<PathBuf> = OnceLock::new();

    REGISTRY_ROOT
        .get_or_init(|| {
            let effective_uid = unsafe { libc::geteuid() };
            let temp_dir = std::env::var_os("TMPDIR")
                .filter(|value| !value.is_empty())
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
            let temp_dir = temp_dir.canonicalize().unwrap_or_else(|err| {
                panic!(
                    "failed to resolve synthetic mount registry temp directory {}: {err}",
                    temp_dir.display()
                )
            });
            let registry_root = temp_dir.join(format!(
                "codex-bwrap-synthetic-mount-targets-{effective_uid}"
            ));
            // A registry symlink can redirect bookkeeping into a writable root
            // that does not overlap TMPDIR, bypassing its read-only mount.
            assert!(
                !registry_root.is_symlink(),
                "synthetic mount registry must not be a symlink: {}",
                registry_root.display()
            );
            registry_root
        })
        .clone()
}

fn hash_path(path: &Path) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in path.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn exit_with_wait_status(status: libc::c_int) -> ! {
    if libc::WIFEXITED(status) {
        std::process::exit(libc::WEXITSTATUS(status));
    }

    if libc::WIFSIGNALED(status) {
        let signal = libc::WTERMSIG(status);
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::kill(libc::getpid(), signal);
        }
        std::process::exit(128 + signal);
    }

    std::process::exit(1);
}

/// Run a short-lived bubblewrap preflight in a child process and capture stderr.
///
/// Strategy:
/// - This is used only by `preflight_proc_mount_support`, which runs `/bin/true`
///   under bubblewrap with `--proc /proc`.
/// - The goal is to detect environments where mounting `/proc` fails (for
///   example, restricted containers), so we can retry the real run with
///   `--no-proc`.
/// - We capture stderr from that preflight to match known mount-failure text.
///   We do not stream it because this is a one-shot probe with a trivial
///   command, and reads are bounded to a fixed max size.
fn run_bwrap_in_child_capture_stderr(bwrap_args: crate::bwrap::BwrapArgs) -> String {
    const MAX_PREFLIGHT_STDERR_BYTES: u64 = 64 * 1024;
    let crate::bwrap::BwrapArgs {
        args,
        preserved_files,
        synthetic_mount_targets,
        ..
    } = bwrap_args;
    let setup_signal_mask = ForwardedSignalMask::block();
    let synthetic_mount_registrations = register_synthetic_mount_targets(&synthetic_mount_targets)
        .unwrap_or_else(|err| exit_with_bwrap_build_error(err));

    let mut pipe_fds = [0; 2];
    let pipe_res = unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if pipe_res < 0 {
        let err = std::io::Error::last_os_error();
        panic!("failed to create stderr pipe for bubblewrap: {err}");
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        panic!("failed to fork for bubblewrap: {err}");
    }

    if pid == 0 {
        reset_forwarded_signal_handlers_to_default();
        setup_signal_mask.restore();
        // Child: redirect stderr to the pipe, then run bubblewrap.
        unsafe {
            close_fd_or_panic(read_fd, "close read end in bubblewrap child");
            if libc::dup2(write_fd, libc::STDERR_FILENO) < 0 {
                let err = std::io::Error::last_os_error();
                panic!("failed to redirect stderr for bubblewrap: {err}");
            }
            close_fd_or_panic(write_fd, "close write end in bubblewrap child");
        }

        exec_bwrap(args, preserved_files, /*transparent_tcp*/ false);
    }

    let signal_forwarders = install_bwrap_signal_forwarders(pid);
    setup_signal_mask.restore();
    // Parent: close the write end and read stderr while the child runs.
    close_fd_or_panic(write_fd, "close write end in bubblewrap parent");

    // SAFETY: `read_fd` is a valid owned fd in the parent.
    let mut read_file = unsafe { File::from_raw_fd(read_fd) };
    let mut stderr_bytes = Vec::new();
    let mut limited_reader = (&mut read_file).take(MAX_PREFLIGHT_STDERR_BYTES);
    if let Err(err) = limited_reader.read_to_end(&mut stderr_bytes) {
        panic!("failed to read bubblewrap stderr: {err}");
    }

    let (_, status) = wait_for_child(pid);
    let cleanup_signal_mask = ForwardedSignalMask::block();
    BWRAP_CHILD_PID.store(0, Ordering::SeqCst);
    cleanup_synthetic_mount_targets(&synthetic_mount_registrations);
    signal_forwarders.restore();
    cleanup_signal_mask.restore();
    if libc::WIFSIGNALED(status) {
        exit_with_wait_status(status);
    }

    String::from_utf8_lossy(&stderr_bytes).into_owned()
}

/// Close an owned file descriptor and panic with context on failure.
///
/// We use explicit close() checks here (instead of ignoring return codes)
/// because this code runs in low-level sandbox setup paths where fd leaks or
/// close errors can mask the root cause of later failures.
fn close_fd_or_panic(fd: libc::c_int, context: &str) {
    let close_res = unsafe { libc::close(fd) };
    if close_res < 0 {
        let err = std::io::Error::last_os_error();
        panic!("{context}: {err}");
    }
}

fn is_proc_mount_failure(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let Some((_, diagnostic)) = line.split_once("Can't mount proc on ") else {
            return false;
        };
        // Bubblewrap 0.12 reports the destination inside the sandbox.
        matches!(
            diagnostic.split_once(": "),
            Some((
                "/newroot/proc" | "/proc",
                "Invalid argument" | "Operation not permitted" | "Permission denied"
            ))
        )
    })
}

struct InnerSeccompCommandArgs<'a> {
    program: &'a Path,
    sandbox_policy_cwd: &'a Path,
    command_cwd: Option<&'a Path>,
    permission_profile: &'a PermissionProfile,
    managed_network: Option<ManagedNetworkSandboxContext>,
    proxy_route_spec: Option<String>,
    command: Vec<String>,
}

/// Build the inner command that applies seccomp after bubblewrap.
fn build_inner_seccomp_command(args: InnerSeccompCommandArgs<'_>) -> Vec<String> {
    let InnerSeccompCommandArgs {
        program,
        sandbox_policy_cwd,
        command_cwd,
        permission_profile,
        managed_network,
        proxy_route_spec,
        command,
    } = args;
    let permission_profile_json = match serde_json::to_string(permission_profile) {
        Ok(json) => json,
        Err(err) => panic!("failed to serialize permission profile: {err}"),
    };

    let mut inner = vec![
        program.to_string_lossy().into_owned(),
        "--sandbox-policy-cwd".to_string(),
        sandbox_policy_cwd.to_string_lossy().to_string(),
    ];
    if let Some(command_cwd) = command_cwd {
        inner.push("--command-cwd".to_string());
        inner.push(command_cwd.to_string_lossy().to_string());
    }
    inner.extend([
        "--permission-profile".to_string(),
        permission_profile_json,
        "--apply-seccomp-then-exec".to_string(),
    ]);
    if let Some(managed_network) = managed_network {
        inner.push("--managed-network".to_string());
        inner.push(
            serde_json::to_string(&managed_network)
                .unwrap_or_else(|err| panic!("failed to serialize managed network context: {err}")),
        );
        let proxy_route_spec = proxy_route_spec
            .unwrap_or_else(|| panic!("managed proxy mode requires a proxy route spec"));
        inner.push("--proxy-route-spec".to_string());
        inner.push(proxy_route_spec);
    }
    inner.push("--".to_string());
    inner.extend(command);
    inner
}

/// Exec the provided argv, panicking with context if it fails.
fn exec_or_panic(command: Vec<String>) -> ! {
    #[expect(clippy::expect_used)]
    let c_command =
        CString::new(command[0].as_str()).expect("Failed to convert command to CString");
    #[expect(clippy::expect_used)]
    let c_args: Vec<CString> = command
        .iter()
        .map(|arg| CString::new(arg.as_str()).expect("Failed to convert arg to CString"))
        .collect();

    let mut c_args_ptrs: Vec<*const libc::c_char> = c_args.iter().map(|arg| arg.as_ptr()).collect();
    c_args_ptrs.push(std::ptr::null());

    unsafe {
        libc::execvp(c_command.as_ptr(), c_args_ptrs.as_ptr());
    }

    // If execvp returns, there was an error.
    let err = std::io::Error::last_os_error();
    panic!("Failed to execvp {}: {err}", command[0].as_str());
}

#[cfg(test)]
#[path = "linux_run_main_tests.rs"]
mod tests;
