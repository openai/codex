use crate::policy_transforms::should_require_platform_sandbox;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemPolicyProjection;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use rustix::fs::AtFlags;
use rustix::fs::StatVfsMountFlags;
use rustix::fs::StatxAttributes;
use rustix::fs::StatxFlags;
use std::cell::OnceCell;
use std::collections::HashSet;
use std::ffi::CString;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const SYSTEM_BWRAP_PROGRAM: &str = "bwrap";
const MISSING_BWRAP_WARNING: &str = concat!(
    "Codex could not find bubblewrap on PATH. ",
    "Install bubblewrap with your OS package manager. ",
    "See the sandbox prerequisites: ",
    "https://developers.openai.com/codex/concepts/sandboxing#prerequisites. ",
    "Codex will use the bundled bubblewrap in the meantime.",
);
const USER_NAMESPACE_WARNING: &str =
    "Codex's Linux sandbox uses bubblewrap and needs access to create user namespaces.";
pub(crate) const WSL1_BWRAP_WARNING: &str = concat!(
    "Codex's Linux sandbox uses bubblewrap, which is not supported on WSL1 ",
    "because WSL1 cannot create the required user namespaces. ",
    "Use WSL2 for sandboxed shell commands."
);
const USER_NAMESPACE_FAILURES: [&str; 4] = [
    "loopback: Failed RTM_NEWADDR",
    "loopback: Failed RTM_NEWLINK",
    "setting up uid map: Permission denied",
    "No permissions to create a new namespace",
];
const SYSTEM_BWRAP_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const SYSTEM_BWRAP_PROBE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SYSTEM_BWRAP_PROBE_STDERR_LIMIT_BYTES: u64 = 64 * 1024;

pub fn system_bwrap_warning(
    permission_profile: &PermissionProfile,
    sandbox_policy_cwd: &Path,
) -> Option<String> {
    if !should_warn_about_system_bwrap(permission_profile) {
        return None;
    }

    let system_bwrap_path = find_system_bwrap_in_path(
        &permission_profile.file_system_sandbox_policy(),
        sandbox_policy_cwd,
    );
    system_bwrap_warning_for_path(system_bwrap_path.as_deref())
}

fn should_warn_about_system_bwrap(permission_profile: &PermissionProfile) -> bool {
    let (file_system_policy, network_policy) = permission_profile.to_runtime_permissions();
    should_require_platform_sandbox(
        &file_system_policy,
        network_policy,
        /*has_managed_network_requirements*/ false,
    )
}

fn system_bwrap_warning_for_path(system_bwrap_path: Option<&Path>) -> Option<String> {
    if is_wsl1() {
        return Some(WSL1_BWRAP_WARNING.to_string());
    }

    let Some(system_bwrap_path) = system_bwrap_path else {
        return Some(MISSING_BWRAP_WARNING.to_string());
    };

    if !system_bwrap_has_user_namespace_access(system_bwrap_path, SYSTEM_BWRAP_PROBE_TIMEOUT) {
        return Some(USER_NAMESPACE_WARNING.to_string());
    }

    None
}

fn system_bwrap_has_user_namespace_access(system_bwrap_path: &Path, timeout: Duration) -> bool {
    let mut child = match Command::new(system_bwrap_path)
        .args([
            "--unshare-user",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "/bin/true",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return true,
    };

    let deadline = Instant::now() + timeout;
    // A pidfd becomes readable when this child exits, even if a descendant retains its stderr.
    // Older kernels and restricted hosts can still use the bounded try_wait loop below.
    // SAFETY: pidfd_open takes the live child's PID and zero flags, and returns an owned fd.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0_u32) };
    if fd >= 0 {
        // SAFETY: the successful syscall returned a new file descriptor owned by this scope.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
        let mut event = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = libc::c_int::try_from(remaining.as_nanos().div_ceil(1_000_000))
            .unwrap_or(libc::c_int::MAX);
        // SAFETY: event is one writable pollfd and pidfd remains open for the duration of poll.
        unsafe { libc::poll(&mut event, 1, timeout_ms) };
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stderr = child.stderr.take().map_or_else(Vec::new, |stderr| {
                    let fd = stderr.as_raw_fd();
                    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                    if flags < 0
                        || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
                    {
                        return Vec::new();
                    }

                    let mut bytes = Vec::new();
                    let mut stderr = stderr.take(SYSTEM_BWRAP_PROBE_STDERR_LIMIT_BYTES);
                    if let Err(err) = stderr.read_to_end(&mut bytes)
                        && err.kind() != ErrorKind::WouldBlock
                    {
                        return bytes;
                    }
                    bytes
                });
                let output = Output {
                    status,
                    stdout: Vec::new(),
                    stderr,
                };
                return output.status.success() || !is_user_namespace_failure(&output);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return true;
                }
                thread::sleep(SYSTEM_BWRAP_PROBE_POLL_INTERVAL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return true;
            }
        }
    }
}

pub(crate) fn is_wsl1() -> bool {
    std::fs::read_to_string("/proc/version")
        .is_ok_and(|proc_version| proc_version_indicates_wsl1(&proc_version))
}

fn proc_version_indicates_wsl1(proc_version: &str) -> bool {
    let proc_version = proc_version.to_ascii_lowercase();
    let mut remaining = proc_version.as_str();
    while let Some(marker) = remaining.find("wsl") {
        let version_start = marker + "wsl".len();
        let version_digits: String = remaining[version_start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(version) = version_digits.parse::<u32>() {
            return version == 1;
        }
        remaining = &remaining[version_start..];
    }

    proc_version.contains("microsoft") && !proc_version.contains("microsoft-standard")
}

fn is_user_namespace_failure(output: &Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr);
    USER_NAMESPACE_FAILURES
        .iter()
        .any(|failure| stderr.contains(failure))
}

pub fn find_system_bwrap_in_path(
    file_system_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
) -> Option<PathBuf> {
    ExecutableCandidate::system_bwrap(file_system_policy, sandbox_policy_cwd)
        .map(|candidate| candidate.program)
}

/// Finds the first canonical PATH executable for use before sandbox construction.
/// Skips candidates under a non-root process cwd and candidates the current user
/// can modify or replace through writes allowed by the filesystem policy.
pub fn find_pre_sandbox_executable_in_path(
    program: &str,
    file_system_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
) -> Option<PathBuf> {
    find_executable_candidate_in_path(program, file_system_policy, sandbox_policy_cwd)
        .map(|candidate| candidate.program)
}

/// The canonical executable and the PATH entries that led to it.
#[derive(Debug)]
pub struct ExecutableCandidate {
    lookup: PathBuf,
    resolved_alias: PathBuf,
    program: PathBuf,
}

impl ExecutableCandidate {
    pub fn system_bwrap(policy: &FileSystemSandboxPolicy, cwd: &Path) -> Option<Self> {
        find_executable_candidate_in_path(SYSTEM_BWRAP_PROGRAM, policy, cwd)
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Shadow the host permission check on the exact PATH entry that won discovery,
    /// including replaceable symlinks and directories on the way to the executable.
    pub fn host_modifiable(&self) -> io::Result<bool> {
        let mut seen = HashSet::new();
        let replacements = [&self.lookup, &self.resolved_alias, &self.program]
            .into_iter()
            .flat_map(|path| path.ancestors())
            .filter(|child| child.file_name().is_some() && seen.insert(*child))
            .map(host_can_replace_entry);
        let mut unknown = None;
        for check in std::iter::once_with(|| host_writable(&self.program)).chain(replacements) {
            match check {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err) => unknown = Some(err),
            }
        }
        unknown.map_or(Ok(false), Err)
    }
}

// These extra filesystem checks are for observation only. Discovery keeps its
// existing conservative treatment of ownership and uncertain permissions.
fn host_writable(path: &Path) -> io::Result<bool> {
    if !current_user_can_modify(path)?
        || rustix::fs::statvfs(path)?
            .f_flag
            .contains(StatVfsMountFlags::RDONLY)
    {
        return Ok(false);
    }
    let stat = rustix::fs::statx(rustix::fs::CWD, path, AtFlags::empty(), StatxFlags::empty())?;
    if stat
        .stx_attributes
        .intersects(StatxAttributes::IMMUTABLE | StatxAttributes::APPEND | StatxAttributes::VERITY)
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(true)
}

fn host_can_replace_entry(child: &Path) -> io::Result<bool> {
    let Some(parent) = child.parent() else {
        return Ok(false);
    };
    if !host_writable(parent)? || !sticky_directory_allows_replacement(parent, child)? {
        return Ok(false);
    }
    // Even with a writable parent, a mount point itself cannot be renamed.
    let stat = rustix::fs::statx(
        rustix::fs::CWD,
        child,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::empty(),
    )?;
    if stat
        .stx_attributes
        .intersects(StatxAttributes::IMMUTABLE | StatxAttributes::APPEND)
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    if std::fs::symlink_metadata(child)?.is_symlink() {
        return Ok(true);
    }
    if !stat
        .stx_attributes_mask
        .contains(StatxAttributes::MOUNT_ROOT)
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(!stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
}

fn find_executable_candidate_in_path(
    program: &str,
    file_system_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
) -> Option<ExecutableCandidate> {
    let search_path = std::env::var_os("PATH")?;
    let cwd = std::env::current_dir().ok()?;
    find_candidate_in_search_paths(
        program,
        std::env::split_paths(&search_path),
        &cwd,
        file_system_policy,
        sandbox_policy_cwd,
    )
}

/// Apply the pre-sandbox executable selection rules to an explicit command context.
pub fn find_executable_in_search_paths(
    program: &str,
    search_paths: impl IntoIterator<Item = PathBuf>,
    cwd: &Path,
    file_system_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
) -> Option<PathBuf> {
    find_candidate_in_search_paths(
        program,
        search_paths,
        cwd,
        file_system_policy,
        sandbox_policy_cwd,
    )
    .map(|candidate| candidate.program)
}

fn find_candidate_in_search_paths(
    program: &str,
    search_paths: impl IntoIterator<Item = PathBuf>,
    cwd: &Path,
    file_system_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
) -> Option<ExecutableCandidate> {
    let search_path = std::env::join_paths(search_paths).ok()?;
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let cwd_is_root = cwd.parent().is_none();
    // For policies with potential writes, a host-protected installation can
    // spare us policy resolution. Prefer the policy once resolved or read-only.
    let read_only = file_system_policy.kind == FileSystemSandboxKind::Restricted
        && !file_system_policy
            .entries
            .iter()
            .any(|entry| entry.access.can_write());
    let policy = OnceCell::new();
    let resolved_policy = || {
        policy
            .get_or_init(|| {
                let mut resolved = file_system_policy
                    .resolve_for_enforcement(
                        sandbox_policy_cwd,
                        FileSystemPolicyProjection::PreSandboxExecutable,
                    )
                    .ok()?;
                for root in &mut resolved.writable_roots {
                    if let Ok(canonical) = std::fs::canonicalize(&root.root)
                        && let Ok(canonical) =
                            AbsolutePathBuf::from_absolute_path_checked(canonical)
                    {
                        for subpath in &mut root.read_only_subpaths {
                            if let Ok(relative) =
                                subpath.as_path().strip_prefix(root.root.as_path())
                            {
                                *subpath = canonical.join(relative);
                            }
                        }
                        root.root = canonical;
                    }
                }
                Some(resolved)
            })
            .as_ref()
    };
    // Losing a write grant does not make previously installed code trustworthy.
    let previous_projects = file_system_policy
        .entries
        .iter()
        .filter_map(|entry| entry.inherited_metadata_source()?.parent())
        .collect::<std::collections::BTreeSet<_>>();
    let policy_can_write = |path: &Path| {
        resolved_policy().is_none_or(|resolved| {
            resolved.has_full_disk_write_access
                || previous_projects.iter().any(|root| path.starts_with(root))
                || resolved
                    .writable_roots
                    .iter()
                    .any(|root| root.is_path_writable(path))
        })
    };
    fn both_allow(
        policy_first: bool,
        policy_allows: impl FnOnce() -> bool,
        host_allows: impl FnOnce() -> bool,
    ) -> bool {
        if policy_first {
            return policy_allows() && host_allows();
        }
        host_allows() && policy_allows()
    }
    let policy_first = || read_only || policy.get().is_some();
    let file_is_writable = |path: &Path| {
        both_allow(
            policy_first(),
            || policy_can_write(path),
            || {
                std::fs::symlink_metadata(path)
                    .map_or(true, |metadata| !metadata.file_type().is_symlink())
                    && current_user_can_modify(path).unwrap_or(true)
            },
        )
    };
    let path_is_replaceable = |path: &Path| {
        path.ancestors().any(|component| {
            let Some(parent) = component.parent() else {
                return false;
            };
            let Some(file_name) = component.file_name() else {
                return false;
            };
            let Ok(parent) = std::fs::canonicalize(parent) else {
                return true;
            };
            // Match policy through parent aliases without resolving the child symlink.
            let component = parent.join(file_name);
            // Read-only carveouts are bind mounts and cannot themselves
            // be renamed/unlinked. Continue checking above them, since a
            // mutable ancestor could still redirect the installation path.
            both_allow(
                policy_first(),
                || {
                    policy_can_write(&parent)
                        && !resolved_policy().is_some_and(|resolved| {
                            resolved.writable_roots.iter().any(|root| {
                                root.read_only_subpaths
                                    .iter()
                                    .any(|path| path.as_path() == component.as_path())
                            })
                        })
                },
                || current_user_can_replace_child(&parent, &component),
            )
        })
    };
    let candidate = std::env::split_paths(&search_path)
        .filter_map(|path| {
            // Let which resolve explicit program paths and expand ~/bin entries.
            let binary = if Path::new(program).components().count() > 1 || path.starts_with("~") {
                PathBuf::from(program)
            } else {
                cwd.join(&path).join(program)
            };
            which::which_in(binary, Some(path), &cwd).ok()
        })
        .find_map(|path| {
            if !path.is_absolute() || path_is_replaceable(&path) {
                return None;
            }
            let file_name = path.file_name()?;
            let resolved_parent = std::fs::canonicalize(path.parent()?).ok()?;
            let resolved_alias = resolved_parent.join(file_name);
            if (!cwd_is_root && resolved_alias.starts_with(&cwd))
                || file_is_writable(&resolved_alias)
                || path_is_replaceable(&resolved_alias)
            {
                return None;
            }
            let resolved_program = std::fs::canonicalize(&path).ok()?;
            // The parent itself can switch profiles before the first child
            // resume. A checkout on PATH is not a system Bubblewrap install.
            if program == SYSTEM_BWRAP_PROGRAM
                && current_user_can_modify(&resolved_program).unwrap_or(true)
                && resolved_program.ancestors().skip(1).any(|dir| {
                    let git = dir.join(".git");
                    git.is_file() || git.join("HEAD").try_exists().unwrap_or(true)
                })
            {
                return None;
            }
            // Preserve read-only carveouts, but also check ancestors: a protected
            // file can still be replaced by renaming a writable parent directory.
            // Host-protected installations remain usable even with full-disk writes.
            if (!cwd_is_root && resolved_program.starts_with(&cwd))
                || file_is_writable(&resolved_program)
                || path_is_replaceable(&resolved_program)
            {
                None
            } else {
                Some(ExecutableCandidate {
                    lookup: path,
                    resolved_alias,
                    program: resolved_program,
                })
            }
        });
    // A failed policy resolution disqualifies the entire lookup.
    if matches!(policy.get(), Some(None)) {
        return None;
    }
    candidate
}

fn current_user_can_replace_child(parent: &Path, child: &Path) -> bool {
    current_user_can_modify(parent).unwrap_or(true)
        && sticky_directory_allows_replacement(parent, child).unwrap_or(true)
}

fn sticky_directory_allows_replacement(parent: &Path, child: &Path) -> io::Result<bool> {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        return Ok(true);
    }
    let parent_metadata = std::fs::metadata(parent)?;
    if parent_metadata.mode() & libc::S_ISVTX == 0 || parent_metadata.uid() == euid {
        return Ok(true);
    }
    Ok(std::fs::symlink_metadata(child)?.uid() == euid)
}

fn current_user_can_modify(path: &Path) -> io::Result<bool> {
    let metadata = std::fs::metadata(path)?;
    // Owners can chmod a currently read-only file or directory before writing it.
    // SAFETY: geteuid has no preconditions.
    if metadata.uid() == unsafe { libc::geteuid() } {
        return Ok(true);
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    // Ask the kernel to check effective credentials, including POSIX ACLs. Older
    // libc faccessat emulation ignores ACLs, which could misclassify a writable path.
    // SAFETY: path is a live, NUL-terminated string, and no pointer is retained.
    if unsafe {
        libc::syscall(
            libc::SYS_faccessat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::W_OK,
            libc::AT_EACCESS,
        )
    } == 0
    {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EACCES | libc::EROFS) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(test)]
#[path = "bwrap_tests.rs"]
mod tests;
