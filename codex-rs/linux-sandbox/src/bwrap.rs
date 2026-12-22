//! Bubblewrap-based filesystem sandboxing for Linux.
//!
//! This module mirrors the semantics used by the macOS Seatbelt sandbox:
//! - the filesystem is read-only by default,
//! - explicit writable roots are layered on top, and
//! - sensitive subpaths such as `.git`, `.agents`, and `.codex` remain
//!   read-only even when their parent root is writable.
//!
//! Restricted execution also hides WSLg's duplicate distro root so it cannot
//! expose filesystem contents outside the policy's path masks. Explicit grants and
//! command paths using that alias are rejected before constructing mounts.
//!
//! The overall Linux sandbox is composed of:
//! - seccomp + `PR_SET_NO_NEW_PRIVS` applied in-process, and
//! - bubblewrap used to construct the filesystem view before exec.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use crate::daemon_mounts::DaemonMasks;
use crate::linux_run_main::synthetic_mount_registry_root;
use crate::mounts::Mount;
use crate::mounts::Op;
use crate::mounts::Source;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::permissions::is_protected_metadata_name;
use codex_protocol::permissions::resolve_denied_path;
use codex_protocol::protocol::FileSystemAccessMode;
use codex_protocol::protocol::FileSystemPath;
use codex_protocol::protocol::FileSystemSandboxPolicy;
use codex_protocol::protocol::FileSystemSpecialPath;
use codex_protocol::protocol::WritableRoot;
use codex_utils_absolute_path::AbsolutePathBuf;
use ignore::WalkState;
use ignore::overrides::OverrideBuilder;
use indexmap::IndexMap;
use indexmap::IndexSet;

/// Linux "platform defaults" that keep common system binaries and dynamic
/// libraries readable when a split filesystem policy requests `:minimal`.
///
/// These are intentionally system-level paths only (plus Nix store roots) so
/// `include_platform_defaults` does not silently widen access to user data.
pub(super) const LINUX_PLATFORM_DEFAULT_READ_ROOTS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/etc",
    "/lib",
    "/lib64",
    "/nix/store",
    "/run/current-system/sw",
];

const MAX_UNREADABLE_GLOB_MATCHES: usize = 8192;
pub(crate) const WSL_INTEROP_DIR: &str = "/run/WSL";
pub(crate) const WSLG_DISTRO_ROOT: &str = "/mnt/wslg/distro";

/// Options that control how bubblewrap is invoked.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BwrapOptions<'a> {
    /// Acquire the registry between glob scanning and mount planning for a real launch.
    pub(crate) register_targets: bool,
    /// Directory granted write access solely through `:tmpdir`.
    pub(crate) implicit_tmpdir_root: Option<&'a Path>,
    /// Whether to mount a fresh `/proc`; disabled by `--no-proc` or mount fallback.
    pub mount_proc: bool,
    /// Enter the cwd used to resolve relative TMPDIR even if PWD names a hidden alias.
    pub require_command_cwd: bool,
    /// Explicitly reuse the caller's PID namespace instead of creating one.
    pub inherit_pid_namespace: bool,
    /// How networking should be configured inside the bubblewrap sandbox.
    pub network_mode: BwrapNetworkMode,
    /// Reserve the destination for this final read-only mount.
    pub file_overlay: Option<&'a Mount>,
    /// Leave descriptor headroom when predicting whether an existing helper can be reused.
    pub reuse_fd_limit: Option<u64>,
    /// Hide the WSL Windows interop socket from commands with restricted filesystem access.
    pub mask_wsl_interop: bool,
    /// Whether the host exposes WSLg's duplicate distro root, which must be hidden
    /// when constructing a restricted filesystem view.
    pub mask_wslg_distro: bool,
    /// Optional maximum depth for expanding unreadable glob patterns.
    ///
    /// Keep this uncapped by default so existing nested deny-read matches are
    /// masked before the sandboxed command starts.
    pub glob_scan_max_depth: Option<usize>,
    /// Reject a reusable helper launch if its mount plan changed during startup.
    pub expected_helper_mounts: Option<&'a str>,
}

impl Default for BwrapOptions<'_> {
    fn default() -> Self {
        Self {
            register_targets: false,
            implicit_tmpdir_root: None,
            mount_proc: true,
            require_command_cwd: false,
            inherit_pid_namespace: false,
            network_mode: BwrapNetworkMode::FullAccess,
            file_overlay: None,
            reuse_fd_limit: None,
            mask_wsl_interop: false,
            mask_wslg_distro: false,
            glob_scan_max_depth: None,
            expected_helper_mounts: None,
        }
    }
}

/// Network policy modes for bubblewrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum BwrapNetworkMode {
    /// Keep access to the host network namespace.
    #[default]
    FullAccess,
    /// Remove access to the host network namespace.
    Isolated,
    /// Intended proxy-only mode.
    ///
    /// Bubblewrap enforces this by unsharing the network namespace. The
    /// proxy-routing bridge is established by the helper process after startup.
    ProxyOnly,
    /// The transparent TCP setup already isolated this command's network namespace.
    PreparedProxy,
}

impl BwrapNetworkMode {
    fn should_unshare_network(self) -> bool {
        matches!(self, Self::Isolated | Self::ProxyOnly)
    }
}

#[derive(Debug)]
pub(crate) struct BwrapArgs {
    pub args: Vec<String>,
    pub(crate) mounts: Vec<Mount>,
    pub proc_self_fd_access: ProcAccess,
    pub preserved_files: Vec<File>,
    pub synthetic_mount_targets: Vec<SyntheticMountTarget>,
    pub(crate) registry: Option<File>,
}

/// How the mounts emitted so far let the inner helper reach /proc/self/fd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcAccess {
    Fresh,
    Inherited,
    /// Hidden or insufficient evidence that the descriptor will be reachable.
    Hidden,
}

impl ProcAccess {
    fn mask(&mut self, path: &Path) {
        let process_subpath = path.strip_prefix("/proc").ok().and_then(|relative| {
            let mut parts = relative.iter();
            let name = parts.next()?.to_str()?;
            (matches!(name, "self" | "thread-self") || name.parse::<u32>().is_ok())
                .then_some(parts.as_path())
        });
        if Path::new("/proc").starts_with(path)
            || path.starts_with("/dev/fd")
            || process_subpath.is_some_and(|subpath| {
                // A regular file directly beside fd (e.g. environ) cannot cover it.
                // Keep aliases and unknown mount targets conservative.
                subpath.starts_with("fd")
                    || subpath.iter().count() != 1
                    || !path.symlink_metadata().is_ok_and(|entry| entry.is_file())
            })
        {
            *self = Self::Hidden;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyntheticMountTargetKind {
    EmptyFile,
    EmptyDirectory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyntheticMountTarget {
    path: PathBuf,
    kind: SyntheticMountTargetKind,
    // If an empty metadata path was already present, remember its inode so
    // cleanup does not delete a real pre-existing file or directory.
    pre_existing_path: Option<FileIdentity>,
}

impl SyntheticMountTarget {
    pub(crate) fn missing(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            kind: SyntheticMountTargetKind::EmptyFile,
            pre_existing_path: None,
        }
    }

    pub(crate) fn missing_empty_directory(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            kind: SyntheticMountTargetKind::EmptyDirectory,
            pre_existing_path: None,
        }
    }

    pub(crate) fn existing_empty_file(path: &Path, metadata: &Metadata) -> Self {
        Self {
            path: path.to_path_buf(),
            kind: SyntheticMountTargetKind::EmptyFile,
            pre_existing_path: Some(FileIdentity::from_metadata(metadata)),
        }
    }

    pub(crate) fn existing_empty_directory(path: &Path, metadata: &Metadata) -> Self {
        Self {
            path: path.to_path_buf(),
            kind: SyntheticMountTargetKind::EmptyDirectory,
            pre_existing_path: Some(FileIdentity::from_metadata(metadata)),
        }
    }

    pub(crate) fn preserves_pre_existing_path(&self) -> bool {
        self.pre_existing_path.is_some()
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn kind(&self) -> SyntheticMountTargetKind {
        self.kind
    }

    pub(crate) fn matches(&self, metadata: &Metadata) -> bool {
        self.pre_existing_path == Some(FileIdentity::from_metadata(metadata))
            && match self.kind {
                SyntheticMountTargetKind::EmptyFile => metadata.is_file(),
                SyntheticMountTargetKind::EmptyDirectory => metadata.is_dir(),
            }
    }
}

/// Build a bubblewrap command from the filesystem's ordered mounts and the
/// namespace and capability flags shared by both filesystem modes.
///
/// Return `command` unchanged when both the filesystem and network are
/// unrestricted. Network isolation alone still needs bubblewrap.
pub(crate) fn create_bwrap_command_args(
    command: Vec<String>,
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
    sandbox_policy_cwd: &Path,
    command_cwd: &Path,
    options: BwrapOptions<'_>,
) -> Result<BwrapArgs> {
    // Full disk write normally skips bwrap, but unreadable glob patterns still
    // need concrete bwrap masks for the matches expanded below.
    let full_filesystem = file_system_sandbox_policy.has_full_disk_write_access()
        && file_system_sandbox_policy
            .get_unreadable_globs_with_cwd(sandbox_policy_cwd)
            .is_empty();
    if full_filesystem && options.network_mode == BwrapNetworkMode::FullAccess {
        return Ok(BwrapArgs {
            args: command,
            mounts: Vec::new(),
            proc_self_fd_access: ProcAccess::Inherited,
            preserved_files: Vec::new(),
            registry: None,
            synthetic_mount_targets: Vec::new(),
        });
    }

    let filesystem = if full_filesystem {
        create_full_filesystem_args(options)
    } else {
        if options.mask_wslg_distro {
            let granted_paths = file_system_sandbox_policy.entries.iter().flat_map(|entry| {
                FileSystemSandboxPolicy::restricted(vec![entry.clone()])
                    .get_readable_roots_with_cwd(sandbox_policy_cwd)
            });
            let executable = command
                .first()
                .filter(|executable| executable.contains('/'))
                .map(|executable| {
                    AbsolutePathBuf::resolve_path_against_base(executable, command_cwd)
                });
            for path in granted_paths
                .map(AbsolutePathBuf::into_path_buf)
                .chain([sandbox_policy_cwd.to_path_buf(), command_cwd.to_path_buf()])
                .chain(executable.map(AbsolutePathBuf::into_path_buf))
            {
                crate::wslg::ensure_supported_path(&path)?;
            }
        }
        create_filesystem_args(file_system_sandbox_policy, sandbox_policy_cwd, options)?
    };

    let mut args = vec![
        "--new-session".to_string(),
        "--die-with-parent".to_string(),
        // Explicitly request a user namespace so even uid 0 in a container
        // can create the other namespaces without ambient CAP_SYS_ADMIN.
        // Ptrace checks also block host procfs root/cwd/fd links when we
        // have to retain the host procfs.
        "--unshare-user".to_string(),
        "--unshare-ipc".to_string(),
    ];
    if !options.inherit_pid_namespace {
        args.push("--unshare-pid".to_string());
    }
    if options.network_mode.should_unshare_network() {
        args.push("--unshare-net".to_string());
    }

    // Restricted mounts can hide a symlink alias for the command cwd. Enter
    // the canonical path unless the helper requires the exact cwd it checked.
    let chdir = if full_filesystem {
        None
    } else if options.require_command_cwd {
        Some(path_to_string(command_cwd))
    } else {
        command_cwd
            .canonicalize()
            .ok()
            .filter(|cwd| cwd.as_path() != command_cwd)
            .map(|cwd| path_to_string(&cwd))
    };
    if let Some(cwd) = chdir {
        args.push("--chdir".to_string());
        args.push(cwd);
    }
    args.push("--cap-drop".to_string());
    args.push("ALL".to_string());
    args.push("--".to_string());
    args.extend(command);
    Ok(BwrapArgs { args, ..filesystem })
}

fn create_full_filesystem_args(options: BwrapOptions<'_>) -> BwrapArgs {
    let mut mounts = vec![
        Op::Write(Source::Path("/".into())).at("/"),
        Op::Dev.at("/dev"),
        Op::SharedMemory.at("/dev/shm"),
    ];
    let proc_self_fd_access = if options.mount_proc {
        mounts.push(Op::Proc.at("/proc"));
        ProcAccess::Fresh
    } else {
        ProcAccess::Inherited
    };
    BwrapArgs {
        args: Vec::new(),
        mounts,
        proc_self_fd_access,
        preserved_files: Vec::new(),
        registry: None,
        synthetic_mount_targets: Vec::new(),
    }
}

/// Build the bubblewrap filesystem mounts for a given filesystem policy.
///
/// The mount order is important:
/// 1. Full-read policies, and restricted policies that explicitly read `/`,
///    use `--ro-bind / /`; other restricted-read policies start from
///    `--tmpfs /` and layer scoped `--ro-bind` mounts.
/// 2. `--dev /dev` mounts a minimal writable `/dev` with standard device nodes
///    (including `/dev/urandom`) even under a read-only root.
/// 3. Unreadable ancestors of writable roots are masked before their child
///    mounts are rebound so nested writable carveouts can be reopened safely.
/// 4. `--bind <root> <root>` re-enables writes for allowed roots, including
///    writable subpaths under `/dev` (for example, `/dev/shm`). Binding `/`
///    recreates the minimal `/dev` before applying any carveouts below it.
/// 5. `--ro-bind <subpath> <subpath>` re-applies read-only protections under
///    those writable roots so protected subpaths win.
/// 6. Nested unreadable carveouts under a writable root are masked after that
///    root is bound, and unrelated unreadable roots are masked afterward.
pub(crate) fn create_filesystem_args(
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
    cwd: &Path,
    options: BwrapOptions<'_>,
) -> Result<BwrapArgs> {
    Ok(create_filesystem_plan(
        file_system_sandbox_policy,
        cwd,
        options,
        MountPlanning::Launch,
    )?
    .args)
}

/// The helper and the launcher must use the same expansion and masking logic.
pub(crate) struct FilesystemPlan {
    pub(crate) args: BwrapArgs,
    pub(crate) masks: Arc<DaemonMasks>,
}

#[derive(Clone, Copy)]
pub(crate) enum MountPlanning<'a> {
    Launch,
    Reuse {
        previous: Option<&'a Arc<DaemonMasks>>,
        cancelled: &'a (dyn Fn() -> bool + Sync),
    },
}

impl MountPlanning<'_> {
    fn check_cancelled(self) -> Result<()> {
        if let Self::Reuse { cancelled, .. } = self
            && cancelled()
        {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        Ok(())
    }
}

pub(crate) fn create_filesystem_plan(
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
    cwd: &Path,
    options: BwrapOptions<'_>,
    planning: MountPlanning<'_>,
) -> Result<FilesystemPlan> {
    let previous = match planning {
        MountPlanning::Launch => None,
        MountPlanning::Reuse { previous, .. } => previous,
    };
    let masks = DaemonMasks::inspect(
        options
            .mask_wslg_distro
            .then_some(Path::new(WSLG_DISTRO_ROOT)),
        previous,
    )?;
    let daemon_directories = &masks.paths;
    let (resolved, unassigned_read_only_paths) =
        file_system_sandbox_policy.resolve_for_linux_mounts(cwd, options.implicit_tmpdir_root)?;
    let mut writable_roots = resolved.writable_roots;
    if writable_roots.is_empty()
        && resolved.has_full_disk_write_access
        && !resolved.unreadable_globs.is_empty()
    {
        writable_roots.push(WritableRoot {
            root: AbsolutePathBuf::from_absolute_path("/")?,
            read_only_subpaths: Vec::new(),
            protected_entries: Default::default(),
            protected_metadata_names: Vec::new(),
        });
    }
    let missing_auto_metadata_read_only_project_root_subpaths: HashSet<PathBuf> =
        file_system_sandbox_policy
            .entries
            .iter()
            .filter(|entry| entry.access == FileSystemAccessMode::Read)
            .filter_map(|entry| {
                let subpath = match &entry.path {
                    FileSystemPath::Special {
                        value:
                            FileSystemSpecialPath::ProjectRoots {
                                subpath: Some(subpath),
                            },
                    } => subpath,
                    _ => return None,
                };
                // Automatic repo-metadata read masks are skipped here so the
                // metadata handling below can apply the root-scoped
                // protection consistently for `.git`, `.agents`, and `.codex`.
                // User-authored `read` rules for other subpaths and `none`
                // rules should keep their normal bwrap behavior, which can mask
                // the first missing component to prevent creation under writable
                // roots.
                let project_subpath = Path::new(subpath);
                if project_subpath != Path::new(".git")
                    && project_subpath != Path::new(".agents")
                    && project_subpath != Path::new(".codex")
                {
                    return None;
                }
                let resolved = AbsolutePathBuf::resolve_path_against_base(subpath, cwd);
                (!resolved.as_path().exists()).then(|| resolved.into_path_buf())
            })
            .collect();
    let mut unreadable_roots = resolved
        .unreadable_roots
        .into_iter()
        .map(AbsolutePathBuf::into_path_buf)
        .collect::<Vec<_>>();
    // Bubblewrap can only mask concrete paths. Expand unreadable glob patterns
    // to the existing matches we can see before constructing the mount overlay;
    // core tool helpers still evaluate the original patterns directly at read time.
    unreadable_roots.extend(
        expand_globs(
            &resolved.unreadable_globs,
            cwd,
            options.glob_scan_max_depth.or(resolved.glob_scan_max_depth),
            planning,
        )?
        .into_iter()
        .map(AbsolutePathBuf::into_path_buf),
    );
    unreadable_roots.sort();
    unreadable_roots.dedup();

    let may_mask = !writable_roots.is_empty() || !unreadable_roots.is_empty();
    let registry = if options.register_targets && may_mask {
        match crate::linux_run_main::lock_registry() {
            Ok(lock) => Some(lock),
            // A read-only temporary volume with no registry cannot host a peer.
            Err(err)
                if err.kind() == io::ErrorKind::ReadOnlyFilesystem
                    && !synthetic_mount_registry_root().try_exists()? =>
            {
                None
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        None
    };
    // An older launcher can still use the command-local temp directory.
    let legacy = if may_mask {
        let shared = synthetic_mount_registry_root();
        std::env::temp_dir()
            .canonicalize()
            .ok()
            .and_then(|dir| Some(dir.join(shared.file_name()?)))
            .filter(|path| *path != shared && path.symlink_metadata().is_ok())
    } else {
        None
    };
    if let Some(path) = &legacy
        && path.is_symlink()
    {
        return Err(CodexErr::Fatal(format!(
            "synthetic mount registry must not be a symlink: {path:?}"
        )));
    }
    // A grant can reach a denied subtree through a different name. Compare mount
    // sources in the host namespace, including denials named through aliases.
    let physical_denials = unreadable_roots
        .iter()
        .map(|path| resolve_denied_path(path))
        .collect::<io::Result<BTreeSet<_>>>()?;
    let additional: Vec<_> = physical_denials
        .iter()
        .filter(|path| unreadable_roots.binary_search(path).is_err())
        .cloned()
        .collect();
    unreadable_roots.extend(additional);

    let mut sources = MountSources {
        fd_ceiling: options.reuse_fd_limit,
        ..Default::default()
    };
    // Legacy verification sees the final mount at each destination.
    let overlay_dest = options.file_overlay.map(|overlay| overlay.dest.as_path());
    let mask_proc = options.mask_wsl_interop || options.mask_wslg_distro;
    let replaced = |path: &Path| {
        Some(path) == overlay_dest
            || (options.mount_proc || mask_proc) && path.starts_with("/proc")
            || options.mask_wsl_interop && path.starts_with(WSL_INTEROP_DIR)
            || options.mask_wslg_distro && path.starts_with(WSLG_DISTRO_ROOT)
    };
    let mut allowed_write_paths = Vec::with_capacity(writable_roots.len());
    let mut writable_mounts = BTreeMap::<PathBuf, Vec<&WritableRoot>>::new();
    for writable_root in &writable_roots {
        let root = writable_root.root.as_path();
        let mount_root = sources.pin(root)?.path.clone();
        validate_mount_source(
            file_system_sandbox_policy,
            cwd,
            &physical_denials,
            &mount_root,
            FileSystemAccessMode::Write,
        )?;
        allowed_write_paths.push(root.to_path_buf());
        if mount_root != root {
            allowed_write_paths.push(mount_root.clone());
        }
        writable_mounts
            .entry(mount_root)
            .or_default()
            .push(writable_root);
    }
    let mut synthetic_roots = Vec::new();
    let mut proc_self_fd_access = ProcAccess::Inherited;
    let mut read_aliases = BTreeSet::new();
    let mut restricted_reads = false;
    let mut args = if resolved.has_full_disk_read_access {
        // Read-only root, then mount a minimal device tree.
        // In bubblewrap (`bubblewrap.c`, `SETUP_MOUNT_DEV`), `--dev /dev`
        // creates the standard minimal nodes: null, zero, full, random,
        // urandom, and tty. `/dev` must be mounted before writable roots so
        // explicit `/dev/*` writable binds remain visible.
        vec![
            Op::Read(Source::Path("/".into())).at("/"),
            Op::Dev.at("/dev"),
        ]
    } else {
        // Start from an empty filesystem and add only the approved readable
        // roots plus a minimal `/dev`.
        let mut args = vec![Op::Tmpfs(None).at("/"), Op::Dev.at("/dev")];

        let mut readable_roots: BTreeMap<&Path, bool> = resolved
            .readable_roots
            .iter()
            .map(|root| (root.as_path(), true))
            .collect();
        if resolved.include_platform_defaults {
            for root in LINUX_PLATFORM_DEFAULT_READ_ROOTS.iter().map(Path::new) {
                if root.exists() {
                    readable_roots.entry(root).or_insert(false);
                }
            }
            if options.inherit_pid_namespace {
                // Reuse the caller's procfs, including its submount masks. Bind it
                // with the other read roots so explicit deny rules still win.
                readable_roots.entry(Path::new("/proc")).or_insert(false);
            }
        }

        // A restricted policy can still explicitly request `/`, which is
        // the broad read baseline. Explicit unreadable carveouts are
        // re-applied later.
        if readable_roots.contains_key(Path::new("/")) {
            args = vec![
                Op::Read(Source::Path("/".into())).at("/"),
                Op::Dev.at("/dev"),
            ];
        } else {
            restricted_reads = true;
            proc_self_fd_access = ProcAccess::Hidden;
            synthetic_roots.extend([Path::new("/dev"), Path::new("/")]);
            let mut read_groups = Vec::new();
            for (&root, &granted) in &readable_roots {
                if !root.exists() {
                    continue;
                }
                // Writable roots are rebound by real target below; mirror that
                // for their restricted-read bootstrap mount. Plain read-only
                // roots must stay logical because callers may execute those
                // paths inside bwrap, such as Bazel runfiles helper binaries.
                let writable = writable_roots
                    .iter()
                    .any(|writable_root| root.starts_with(writable_root.root.as_path()));
                let explicit = writable || granted;
                let physical = if explicit {
                    sources.pin(root)?.path.clone()
                } else {
                    fs::canonicalize(root)?
                };
                let source = physical.as_path();
                let requested = if writable { source } else { root };
                let destination = sources.read_destination(requested, &args)?;
                let mount_root = destination.as_path();
                if !writable && (root != source || mount_root != source) {
                    validate_mount_source(
                        file_system_sandbox_policy,
                        cwd,
                        &physical_denials,
                        source,
                        FileSystemAccessMode::Read,
                    )?;
                }
                if mount_root != requested && root.is_symlink() {
                    // Keep the target's independent grants, especially a grant
                    // of just one child. Do not reopen the whole directory.
                    if readable_roots.keys().any(|p| {
                        (p.starts_with(mount_root) || (*p != source && p.starts_with(source)))
                            && p.exists()
                    }) || sources
                        .read_source(mount_root, &args)
                        .is_some_and(|path| fs::canonicalize(path).is_ok_and(|path| path == source))
                    {
                        continue;
                    }
                    if fs::canonicalize(requested)? != source {
                        return Err(CodexErr::Fatal(format!(
                            "sandbox read grant changed while resolving {}",
                            root.display()
                        )));
                    }
                }
                if mount_root != source {
                    // Only a second mount needs a second copy of the descendant masks.
                    for denied in &physical_denials {
                        if let Ok(suffix) = denied.strip_prefix(source) {
                            // A host rename can detach a temporary placeholder in an alias.
                            if !denied.try_exists()? {
                                return Err(CodexErr::Fatal(format!(
                                    "sandbox cannot expose read-only alias {} with missing denied path {}",
                                    root.display(),
                                    denied.display()
                                )));
                            }
                            unreadable_roots.push(mount_root.join(suffix));
                        }
                    }
                }
                // With legacy bubblewrap the inner helper verifies each pinned bind
                // at its final destination. Deny masks and a fresh procfs hide it.
                if unreadable_roots
                    .iter()
                    .any(|deny| mount_root.starts_with(deny))
                {
                    continue;
                }
                // The writable bind supplies metadata before its final mask. A bootstrap
                // pin would make legacy verification compare against a replaced inode.
                if mount_root
                    .ancestors()
                    .any(|p| writable_mounts.contains_key(p))
                    && mount_root
                        .file_name()
                        .is_some_and(is_protected_metadata_name)
                {
                    continue;
                }
                if replaced(mount_root) {
                    if Some(mount_root) == overlay_dest {
                        // Reserve the overlay's mount point before sealing the root.
                        args.push(Op::Read(Source::Path("/dev/null".into())).at(mount_root));
                    }
                    continue;
                }
                if mount_root != source {
                    read_aliases.insert(mount_root.to_owned());
                }
                synthetic_roots.retain(|path| !path.starts_with(mount_root));
                let bind = if explicit {
                    Source::Fd(Arc::clone(&sources.grants[root].file))
                } else {
                    Source::Path(source.to_owned())
                };
                let start = args.len();
                sources.bind(&mut args, Op::Read(bind).at(mount_root))?;
                finish_bind(
                    &mut args,
                    &mut proc_self_fd_access,
                    source,
                    mount_root,
                    daemon_directories,
                )?;
                read_groups.push(start..args.len());
            }
            sources.finish_reads(&mut args, read_groups);
        }

        args
    };
    if !restricted_reads {
        finish_bind(
            &mut args,
            &mut proc_self_fd_access,
            Path::new("/"),
            Path::new("/"),
            daemon_directories,
        )?;
    }
    let mut bwrap_args = BwrapArgs {
        args: Vec::new(),
        mounts: args,
        registry,
        proc_self_fd_access,
        preserved_files: Vec::new(),
        synthetic_mount_targets: Vec::new(),
    };
    let mut alias_denials = Vec::new();
    for (mount_root, aliases) in &writable_mounts {
        for alias in aliases {
            let root = alias.root.as_path();
            if mount_root != root {
                alias_denials.extend(unreadable_roots.iter().filter_map(|path| {
                    path.strip_prefix(root)
                        .ok()
                        .map(|suffix| mount_root.join(suffix))
                }));
            }
        }
    }
    unreadable_roots.extend(alias_denials);
    unreadable_roots.sort();
    unreadable_roots.dedup();
    let unreadable_paths: HashSet<PathBuf> = unreadable_roots.iter().cloned().collect();
    // Pin the directories between nested writable mounts so a rename cannot
    // move project metadata away from the path protected on the next launch.
    let mut ancestors = BTreeMap::<&Path, BTreeSet<&Path>>::new();
    for nested_root in writable_mounts.keys() {
        let mut inner_mount = nested_root.as_path();
        for ancestor in nested_root.ancestors().skip(1) {
            if writable_mounts.contains_key(ancestor) {
                ancestors.entry(ancestor).or_default().extend(
                    inner_mount
                        .ancestors()
                        .skip(1)
                        .take_while(|path| *path != ancestor),
                );
                break;
            }
            if unreadable_paths.contains(ancestor) {
                // A replacement mount isolates the subtree below it.
                inner_mount = ancestor;
            }
        }
    }
    // Schedule masks by bind destination. A logical write alias can also
    // have its own read mount, which needs its own mask in the final pass.
    // Unreadable paths nested under a broader writable root are applied after
    // that broader root is bound, then reopened by any deeper writable child.
    let mut unreadable_ancestors_of_writable_roots: Vec<PathBuf> = unreadable_roots
        .iter()
        .filter(|path| {
            let unreadable_root = path.as_path();
            !writable_mounts
                .keys()
                .any(|root| unreadable_root.starts_with(root))
                && writable_mounts
                    .keys()
                    .any(|root| root.starts_with(unreadable_root))
        })
        .cloned()
        .collect();
    unreadable_ancestors_of_writable_roots.sort_by_key(|path| path_depth(path));

    let writes = allowed_write_paths.as_slice();
    for unreadable_root in &unreadable_ancestors_of_writable_roots {
        mask_denial(&mut sources, &mut bwrap_args, unreadable_root, writes)?;
    }

    // Path ordering visits parents before descendants. Bind each physical root
    // once and apply its deny masks after every alias's read-only carveouts.
    let mut applied_read_only = IndexSet::<PathBuf>::new();
    for (mount_root, aliases) in &writable_mounts {
        let mount_root = mount_root.as_path();
        if replaced(mount_root) {
            continue;
        }
        // If a denied ancestor was already masked, recreate any missing mount
        // target parents before binding the narrower writable descendant.
        if let Some(masking_root) = unreadable_roots
            .iter()
            .map(PathBuf::as_path)
            .filter(|unreadable_root| mount_root.starts_with(unreadable_root))
            .max_by_key(|unreadable_root| path_depth(unreadable_root))
        {
            append_mount_target_parent_dir_args(&mut bwrap_args.mounts, mount_root, masking_root);
        }

        synthetic_roots.retain(|path| !path.starts_with(mount_root));
        let pinned = &sources.grants[aliases[0].root.as_path()];
        let bind = Op::Write(Source::Fd(Arc::clone(&pinned.file))).at(mount_root);
        sources.bind(&mut bwrap_args.mounts, bind)?;
        let mut missing_parents = HashSet::new();
        let mut parents = BTreeSet::new();
        parents.extend(
            ancestors
                .get(mount_root)
                .into_iter()
                .flatten()
                .map(|p| p.to_path_buf()),
        );
        let mut read_only_mounts = IndexSet::new();
        for writable_root in aliases {
            let root = writable_root.root.as_path();
            let read_only_subpaths = writable_root
                .read_only_subpaths
                .iter()
                // A physical read rule can fall outside every configured writable alias.
                // Match it against this bind's destination. A bind at or below the
                // read rule still reopens the explicitly writable subtree.
                .chain(unassigned_read_only_paths.iter().filter(|path| {
                    root != mount_root
                        && path.as_path() != mount_root
                        && path.starts_with(mount_root)
                }));
            // Keep the logical ownership decision with the physical path. A nested root
            // that declares the same carveout can mount it after its own writable bind.
            let mut deferred_by_path = IndexMap::new();
            for path in read_only_subpaths {
                let target = plan_read_only_mount(
                    writable_root,
                    mount_root,
                    path,
                    |p| sources.file_type(p, &bwrap_args.mounts),
                    &mut parents,
                    &mut missing_parents,
                )?;
                if unreadable_paths.contains(path.as_path())
                    || missing_auto_metadata_read_only_project_root_subpaths
                        .contains(path.as_path())
                {
                    continue;
                }
                let deferred = writable_roots.iter().any(|nested| {
                    nested.root != writable_root.root
                        && nested.root.starts_with(root)
                        && path.starts_with(&nested.root)
                        && nested.read_only_subpaths.contains(path)
                });
                *deferred_by_path.entry(target).or_insert(false) |= deferred;
            }
            for name in &writable_root.protected_metadata_names {
                deferred_by_path
                    .entry(mount_root.join(name))
                    .or_insert(false);
            }
            deferred_by_path.sort_by_key(|path, _| path_depth(path));
            for (subpath, deferred) in deferred_by_path {
                if let Some(symlink) =
                    first_writable_symlink_component_in_path(&subpath, &allowed_write_paths)
                {
                    /*
                     * A read-only carveout under a writable symlink cannot be made reliable
                     * with bwrap path arguments. Binding the symlink's current target would
                     * only protect a startup-time snapshot; the sandboxed process could
                     * replace the writable symlink before it reads through the logical path.
                     */
                    return Err(CodexErr::Fatal(format!(
                        "cannot enforce sandbox read-only path {} because it crosses writable symlink {}",
                        subpath.display(),
                        symlink.display()
                    )));
                }
                // Defer only the mount, after the same validation as an immediate mount.
                if !deferred {
                    read_only_mounts.insert(subpath);
                }
            }
        }
        if mount_root == Path::new("/") {
            // The root bind shadows the earlier device tree and applies nodev.
            // Recreate only standard devices before applying explicit deny masks.
            bwrap_args
                .mounts
                .extend([Op::Dev.at("/dev"), Op::SharedMemory.at("/dev/shm")]);
        }
        for path in parents {
            // Only the host-backed descendants of /dev/shm need ancestor binds.
            // Binding /dev here would expose host devices over the synthetic tree.
            if replaced(&path)
                || (mount_root == Path::new("/")
                    && path.starts_with("/dev")
                    && (!path.starts_with("/dev/shm") || path == Path::new("/dev/shm")))
            {
                continue;
            }
            // A peer sealed this missing parent. Reuse the empty view
            // instead of pinning a directory that the mask would cover.
            if let Some(target) = crate::linux_run_main::active_synthetic_target(&path)
                && target.kind() == SyntheticMountTargetKind::EmptyDirectory
                && directory_is_empty(&path)
                && unreadable_roots.iter().any(|deny| deny.starts_with(&path))
                && !allowed_write_paths
                    .iter()
                    .any(|root| root.starts_with(&path))
                && !read_only_mounts.iter().any(|read| read.starts_with(&path))
            {
                sources.mask_empty(&mut bwrap_args, target);
                continue;
            }
            let source = sources.pin(&path)?;
            if source.path != path || !source.file.metadata()?.is_dir() {
                return Err(CodexErr::Fatal(format!("mount ancestor changed: {path:?}")));
            }
            let bind = Op::Write(Source::Fd(Arc::clone(&source.file))).at(path);
            sources.bind(&mut bwrap_args.mounts, bind)?;
        }
        finish_bind(
            &mut bwrap_args.mounts,
            &mut bwrap_args.proc_self_fd_access,
            mount_root,
            mount_root,
            daemon_directories,
        )?;

        // Reapply strict descendants of this bind without overriding a narrower
        // write grant. Preserve policy order for unrelated paths at equal depth.
        read_only_mounts.extend(
            applied_read_only
                .iter()
                .filter(|path| path.as_path() != mount_root && path.starts_with(mount_root))
                .cloned(),
        );
        read_only_mounts.sort_by_key(|path| path_depth(path));
        for subpath in &read_only_mounts {
            // Keep the carveout for a reopened writable child, where the
            // ancestor denial stops hiding its destination.
            if replaced(subpath)
                || subpath
                    .ancestors()
                    .take_while(|ancestor| ancestor.starts_with(mount_root))
                    .any(|ancestor| unreadable_paths.contains(ancestor))
            {
                continue;
            }
            append_read_only_subpath_args(
                &mut bwrap_args,
                &mut sources,
                subpath,
                &allowed_write_paths,
                daemon_directories,
            )?;
        }
        applied_read_only.extend(read_only_mounts);
        // Protect the registry only where a writable bind exposes it. Apply
        // this before deny masks so a denied parent stays hidden, rather than
        // trying to recreate the registry beneath an already read-only tmpfs.
        for registry_root in
            std::iter::once(synthetic_mount_registry_root()).chain(legacy.iter().cloned())
        {
            let registry_mount = if registry_root.starts_with(mount_root) {
                Some(registry_root.as_path())
            } else if mount_root.starts_with(&registry_root) {
                Some(mount_root)
            } else {
                None
            };
            if let Some(registry_mount) = registry_mount {
                crate::linux_run_main::ensure_registry(&registry_root)?;
                let bind = Op::Read(Source::Path(registry_mount.to_path_buf())).at(registry_mount);
                sources.record(&mut bwrap_args.mounts, bind);
                finish_bind(
                    &mut bwrap_args.mounts,
                    &mut bwrap_args.proc_self_fd_access,
                    &fs::canonicalize(registry_mount)?,
                    registry_mount,
                    daemon_directories,
                )?;
            }
        }
        let first_deny = bwrap_args.mounts.len();
        for unreadable_root in unreadable_roots
            .iter()
            .filter(|path| path.starts_with(mount_root))
        {
            // The outer tmpfs hides its descendants until a later writable bind
            // reopens them. A denied directory on a route to a writable child
            // still needs its own execute-only mask to prevent directory listing.
            let covered = unreadable_root
                .ancestors()
                .skip(1)
                .take_while(|parent| parent.starts_with(mount_root))
                .any(|parent| unreadable_paths.contains(parent));
            if covered
                && !allowed_write_paths
                    .iter()
                    .any(|writable| writable.starts_with(unreadable_root))
            {
                validate_unreadable_root(unreadable_root, &allowed_write_paths)?;
                continue;
            }
            mask_denial(&mut sources, &mut bwrap_args, unreadable_root, writes)?;
        }
        check_mask_ancestors(&missing_parents, &bwrap_args.mounts[first_deny..])?;
    }

    let mut rootless_unreadable_roots: Vec<PathBuf> = unreadable_roots
        .iter()
        .filter(|path| {
            let unreadable_root = path.as_path();
            !writable_mounts
                .keys()
                .any(|root| unreadable_root.starts_with(root) || root.starts_with(unreadable_root))
        })
        .cloned()
        .collect();
    rootless_unreadable_roots.sort_by_key(|path| path_depth(path));
    for unreadable_root in rootless_unreadable_roots {
        // A writable alias normally reaches the already-masked physical bind.
        // A separate read view above it needs the mask at both destinations.
        if is_within_allowed_write_paths(&unreadable_root, writes)
            && !unreadable_root
                .ancestors()
                .any(|p| read_aliases.contains(p))
        {
            continue;
        }
        // No writable mount intersects this path. A masked ancestor already
        // hides it, even when that ancestor leads to a reopened sibling.
        if unreadable_root
            .ancestors()
            .skip(1)
            .any(|parent| unreadable_paths.contains(parent))
        {
            validate_unreadable_root(&unreadable_root, &allowed_write_paths)?;
            continue;
        }
        mask_denial(&mut sources, &mut bwrap_args, &unreadable_root, writes)?;
    }

    if options.mask_wslg_distro
        && !unreadable_roots.iter().any(|denied| {
            let distro = Path::new(WSLG_DISTRO_ROOT);
            distro.starts_with(denied)
                && !allowed_write_paths.iter().any(|root| {
                    root.starts_with(denied)
                        && (distro.starts_with(root) || root.starts_with(distro))
                })
        })
    {
        // Use the expanded masks, including symlink targets from deny globs.
        // An already hidden ancestor cannot accommodate a new child mount.
        // Otherwise apply this after every grant to exclude the duplicate view.
        bwrap_args.mounts.extend([
            Op::Tmpfs(Some(0)).at(WSLG_DISTRO_ROOT),
            Op::RemountReadOnly.at(WSLG_DISTRO_ROOT),
        ]);
    }

    // Directory deny masks are already sealed. A mask over / also hides /dev.
    synthetic_roots.retain(|path| {
        !unreadable_roots
            .iter()
            .any(|denied| path.starts_with(denied))
    });
    if options.mask_wsl_interop {
        // WSL's Windows-process bridge uses Unix sockets under /run/WSL.
        // Mask them after all filesystem binds so network access cannot bypass
        // the Linux filesystem policy by launching an unrestricted Windows process.
        bwrap_args.mounts.push(Op::Tmpfs(None).at(WSL_INTEROP_DIR));
        if restricted_reads {
            synthetic_roots.push(Path::new(WSL_INTEROP_DIR));
        }
    }
    if mask_proc && !options.mount_proc {
        // Without a fresh procfs, the root bind retains the host procfs.
        // Hide it so host process roots cannot restore the masked WSL views.
        bwrap_args.mounts.push(Op::Tmpfs(None).at("/proc"));
        bwrap_args.proc_self_fd_access = ProcAccess::Hidden;
        if restricted_reads {
            synthetic_roots.push(Path::new("/proc"));
        }
    }
    if options.mount_proc {
        // A fresh procfs hides earlier masks. Replaying host PID paths inside
        // the new namespace cannot reliably identify the denied objects.
        let proc_root = Path::new("/proc");
        if let Some(denied) = unreadable_roots.iter().find(|denied| {
            denied.starts_with(proc_root)
                || (proc_root.starts_with(denied) && !writable_mounts.contains_key(proc_root))
        }) {
            return Err(CodexErr::Fatal(format!(
                "cannot enforce sandbox deny-read path {} with a fresh procfs",
                denied.display()
            )));
        }
        bwrap_args.mounts.push(Op::Proc.at("/proc"));
        bwrap_args.proc_self_fd_access = ProcAccess::Fresh;
    }
    // Bubblewrap must finish creating mount points before sealing their backing
    // directories. --remount-ro is nonrecursive, so writable child mounts survive.
    for path in synthetic_roots {
        bwrap_args.mounts.push(Op::RemountReadOnly.at(path));
    }
    // A peer may own a mount point or its ancestor, even for a read-only
    // bind. Share that lifetime, and never cache a helper with a lease.
    let mut seen = HashSet::new();
    for mount in bwrap_args.mounts.iter().filter(|_| may_mask) {
        for path in mount.dest.ancestors() {
            if !seen.insert(path) {
                break;
            }
            if let Some(dir) = &legacy
                && crate::linux_run_main::has_legacy_owner(dir, path)
            {
                return Err(CodexErr::Fatal(format!(
                    "older sandbox still owns mount point {path:?} in a separate registry"
                )));
            }
            if let Some(target) = crate::linux_run_main::active_synthetic_target(path) {
                bwrap_args.synthetic_mount_targets.push(target);
            }
        }
    }
    for source in sources.grants.values() {
        // Ownership and protection lookups by name must still describe the
        // tree that Bubblewrap will mount through the descriptor.
        verify_pin(
            &source.path,
            source.file.as_ref(),
            rustix::fs::CWD,
            &source.path,
        )?;
        for restriction in physical_denials.iter().chain(daemon_directories) {
            check_restriction_case(&source.path, restriction)?;
        }
    }
    for root in writable_mounts.keys() {
        for restriction in &applied_read_only {
            check_restriction_case(root, restriction)?;
        }
        for restriction in &unassigned_read_only_paths {
            check_restriction_case(root, restriction)?;
        }
    }
    // Never publish a reusable process under a plan different from the one
    // actually handed to Bubblewrap. The executor can still launch it afresh.
    if let Some(expected) = options.expected_helper_mounts
        && crate::helper_mounts::MountSnapshot::from_plan(&bwrap_args, Arc::clone(&masks))
            .and_then(|mounts| mounts.digest())
            .as_deref()
            != Some(expected)
    {
        return Err(CodexErr::Fatal(
            "filesystem helper mounts changed during launch".into(),
        ));
    }
    Ok(FilesystemPlan {
        args: bwrap_args,
        masks,
    })
}

/// Compare the pin to a directory entry without following a replacement leaf symlink.
/// An empty name compares two open descriptors.
fn verify_pin(label: &Path, pin: impl AsFd, parent: impl AsFd, name: &Path) -> Result<()> {
    let flags = rustix::fs::AtFlags::EMPTY_PATH | rustix::fs::AtFlags::SYMLINK_NOFOLLOW;
    let named = rustix::fs::statat(parent, name, flags).map_err(io::Error::from)?;
    let pinned = rustix::fs::fstat(pin).map_err(io::Error::from)?;
    if (pinned.st_dev, pinned.st_ino) != (named.st_dev, named.st_ino) {
        return Err(CodexErr::Fatal(format!("mount source changed: {label:?}")));
    }
    Ok(())
}

fn opened_path(fd: &impl AsRawFd) -> io::Result<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// A synthetic root distinguishes names that a host filesystem may fold
/// together. Let the kernel compare ambiguous prefixes, including those
/// whose UTF-8 encodings differ in length.
fn check_restriction_case(grant: &Path, restriction: &Path) -> Result<()> {
    if grant.starts_with(restriction) || restriction.starts_with(grant) {
        return Ok(());
    }
    for (a, b) in grant.iter().zip(restriction.iter()) {
        let (a, b) = (a.as_encoded_bytes(), b.as_encoded_bytes());
        if a.is_ascii() && b.is_ascii() && !a.eq_ignore_ascii_case(b) {
            return Ok(());
        }
    }
    let depth = grant.iter().count().min(restriction.iter().count());
    let prefix = |path: &Path| path.iter().take(depth).collect::<PathBuf>();
    let (a, b) = (prefix(grant), prefix(restriction));
    use rustix::fs::AtFlags;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::StatxFlags;
    use rustix::io::Errno;
    let open =
        |path: &Path| match rustix::fs::open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()) {
            Ok(fd) => Ok(Some(File::from(fd))),
            Err(Errno::NOENT | Errno::NOTDIR) => Ok(None),
            Err(err) => Err(io::Error::from(err)),
        };
    let Some(left) = open(&a)? else { return Ok(()) };
    let Some(right) = open(&b)? else {
        return Ok(());
    };
    let metadata = left.metadata()?;
    if FileIdentity::from_metadata(&metadata) != FileIdentity::from_metadata(&right.metadata()?) {
        return Ok(());
    }
    // Two directory entries for an ordinary hard-linked file retain their own
    // policy. Compare mount IDs so a second bind of one entry isn't mistaken for two.
    if !a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
        && metadata.is_file()
        && metadata.nlink() > 1
        && opened_path(&left)? != opened_path(&right)?
    {
        let mount = |file: &File| {
            rustix::fs::statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
                .ok()
                .filter(|s| s.stx_mask & StatxFlags::MNT_ID.bits() != 0)
                .map(|s| s.stx_mnt_id)
        };
        if let Some(id) = mount(&left)
            && mount(&right) == Some(id)
        {
            return Ok(());
        }
    }
    Err(CodexErr::Fatal(format!(
        "sandbox restriction uses ambiguous path casing: {restriction:?}"
    )))
}

/// Keep the object used to validate a grant alive until bubblewrap verifies the mount.
struct PinnedMountSource {
    path: PathBuf,
    file: Arc<File>,
}

/// Cache one open object per grant. Only mounts already emitted into the
/// sandbox contribute to lookups by destination, including nested binds.
#[derive(Default)]
struct MountSources {
    fd_ceiling: Option<u64>,
    grants: BTreeMap<PathBuf, PinnedMountSource>,
    mounts: BTreeMap<PathBuf, usize>,
}

impl MountSources {
    fn pin(&mut self, root: &Path) -> Result<&PinnedMountSource> {
        use rustix::fs::Mode;
        use rustix::fs::OFlags;
        use std::collections::btree_map::Entry;
        let entry = match self.grants.entry(root.to_owned()) {
            Entry::Occupied(entry) => return Ok(entry.into_mut()),
            Entry::Vacant(entry) => entry,
        };
        let path = fs::canonicalize(root)?;
        let flags = OFlags::PATH | OFlags::CLOEXEC;
        let fd = rustix::fs::open(&path, flags, Mode::empty()).map_err(io::Error::from)?;
        let fd = crate::proxy_lifecycle::move_fd_above_stdio(fd)?;
        if self
            .fd_ceiling
            .is_some_and(|limit| fd.as_raw_fd() as u64 >= limit)
        {
            return Err(
                io::Error::other("too many open files to cache this filesystem helper").into(),
            );
        }
        let spelling = opened_path(&fd)?;
        if spelling != path {
            // Case-insensitive filesystems can give realpath and procfs different
            // spellings. Accept the name only if a symlink-free lookup still
            // reaches the pinned object.
            let checked = rustix::fs::openat2(
                rustix::fs::CWD,
                &path,
                flags,
                Mode::empty(),
                rustix::fs::ResolveFlags::NO_SYMLINKS,
            )
            .map_err(io::Error::from)?;
            verify_pin(root, &fd, &checked, Path::new(""))?;
            if opened_path(&checked)? != spelling {
                return Err(CodexErr::Fatal(format!("mount source changed: {root:?}")));
            }
        }
        Ok(entry.insert(PinnedMountSource {
            path,
            file: Arc::new(fd.into()),
        }))
    }

    // Bootstrap reads have host sources and fully resolved destinations. A later parent
    // hides the entire earlier bind, including its socket masks. Don't emit that group:
    // a legacy verifier could never authenticate it in the final view.
    fn finish_reads(&mut self, plan: &mut Vec<Mount>, groups: Vec<std::ops::Range<usize>>) {
        let mut retained = BTreeMap::new();
        let mut groups = groups.into_iter().peekable();
        let mut reads = std::mem::take(plan).into_iter().enumerate();
        while let Some((i, mount)) = reads.next() {
            if let Some(group) = groups.next_if(|g| g.start == i) {
                if self.last_covering(&mount.dest) != Some(i) {
                    reads.by_ref().take(group.len() - 1).for_each(drop);
                    continue;
                }
                retained.insert(mount.dest.clone(), plan.len());
            }
            plan.push(mount);
        }
        self.mounts = retained;
    }

    fn last_covering(&self, path: &Path) -> Option<usize> {
        // The last covering mount wins, including when a later parent hides a child.
        path.ancestors()
            .filter_map(|p| self.mounts.get(p))
            .copied()
            .max()
    }

    fn covering<'a>(&self, path: &Path, plan: &'a [Mount]) -> Option<&'a Mount> {
        self.last_covering(path).map(|i| &plan[i])
    }

    fn file_type(&self, path: &Path, plan: &[Mount]) -> io::Result<Option<rustix::fs::FileType>> {
        let lookup = match self.covering(path, plan) {
            Some(Mount {
                dest,
                op: Op::Read(Source::Fd(file)) | Op::Write(Source::Fd(file)),
            }) => {
                let suffix = path.strip_prefix(dest).map_err(io::Error::other)?;
                rustix::fs::statat(file.as_ref(), suffix, rustix::fs::AtFlags::EMPTY_PATH)
            }
            _ => rustix::fs::stat(self.read_source(path, plan).as_deref().unwrap_or(path)),
        };
        match lookup {
            Ok(stat) => Ok(Some(rustix::fs::FileType::from_raw_mode(stat.st_mode))),
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => Ok(None),
            // A restricted root starts empty. An inaccessible host path
            // outside every bind cannot supply a file to this namespace.
            Err(rustix::io::Errno::ACCESS)
                if matches!(plan.first(), Some(m) if m.dest == Path::new("/") && matches!(m.op, Op::Tmpfs(_)))
                    && !plan
                        .iter()
                        .skip(1)
                        .any(|m| path.starts_with(&m.dest) || m.dest.starts_with(path)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    // Index empty placeholders in the same order as live binds. A later
    // grant can cover a mask, so cleanup registrations alone are not proof
    // that a denied child is still hidden.
    fn mask_empty(&mut self, args: &mut BwrapArgs, mut target: SyntheticMountTarget) {
        if !target.preserves_pre_existing_path()
            && let Some(shared) = crate::linux_run_main::active_synthetic_target(target.path())
        {
            target = shared;
        }
        let path = target.path();
        args.proc_self_fd_access.mask(path);
        match target.kind() {
            SyntheticMountTargetKind::EmptyFile => {
                self.record(&mut args.mounts, Op::EmptyFile.at(path));
            }
            SyntheticMountTargetKind::EmptyDirectory => {
                self.record(&mut args.mounts, Op::Tmpfs(Some(0o555)).at(path));
                args.mounts.push(Op::RemountReadOnly.at(path));
            }
        }
        args.synthetic_mount_targets.push(target);
    }

    fn bind(&mut self, plan: &mut Vec<Mount>, mount: Mount) -> Result<()> {
        // A carveout and its writable ancestors must refer to objects in
        // the pinned tree, even if the host replaced the original pathname.
        if let Some(Mount {
            dest,
            op: Op::Write(Source::Fd(parent)),
        }) = self.covering(&mount.dest, plan)
            && let Op::Read(Source::Fd(file)) | Op::Write(Source::Fd(file)) = &mount.op
        {
            let suffix = mount.dest.strip_prefix(dest).map_err(io::Error::other)?;
            verify_pin(&mount.dest, file.as_ref(), parent.as_ref(), suffix)?;
        }
        self.record(plan, mount);
        Ok(())
    }

    fn record(&mut self, plan: &mut Vec<Mount>, mount: Mount) {
        self.mounts.insert(mount.dest.clone(), plan.len());
        plan.push(mount);
    }

    fn read_source(&self, path: &Path, plan: &[Mount]) -> Option<PathBuf> {
        let mount = self.covering(path, plan)?;
        let source = match &mount.op {
            Op::Read(Source::Path(source)) => source.clone(),
            Op::Read(Source::Fd(file)) => {
                PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
            }
            _ => return None,
        };
        let suffix = path.strip_prefix(&mount.dest).ok()?;
        Some(if suffix.as_os_str().is_empty() {
            source
        } else {
            source.join(suffix)
        })
    }

    /// Resolve inherited links against the mounts already installed. A later
    /// bind can redirect the original spelling, so project masks onto this
    /// same destination. Unmounted prefixes are empty in the synthetic root.
    fn read_destination(&self, path: &Path, plan: &[Mount]) -> io::Result<PathBuf> {
        use std::path::Component;
        let mut dest = PathBuf::new();
        let mut pending = path.to_owned();
        'links: for _ in 0..=40 {
            let mut parts = pending.components();
            while let Some(part) = parts.next() {
                match part {
                    Component::ParentDir => {
                        dest.pop();
                    }
                    Component::Normal(name) => {
                        dest.push(name);
                        if self.covering(&dest, plan).is_some_and(|m| m.dest == dest) {
                            continue;
                        }
                        let link = if let Some(source) = self.read_source(&dest, plan) {
                            fs::read_link(source)
                        } else if dest == Path::new("/dev/ptmx") {
                            // --dev creates this relative symlink in every bootstrap view.
                            Ok(PathBuf::from("pts/ptmx"))
                        } else {
                            continue;
                        };
                        match link {
                            Ok(link) => {
                                dest.pop();
                                pending = link.join(parts.as_path());
                                continue 'links;
                            }
                            Err(err)
                                if matches!(
                                    err.raw_os_error(),
                                    Some(libc::EINVAL | libc::ENOENT)
                                ) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    Component::CurDir => {}
                    Component::Prefix(_) | Component::RootDir => dest.push(part),
                }
            }
            return Ok(dest);
        }
        Err(io::Error::from_raw_os_error(libc::ELOOP))
    }
}

/// Only an independently granted path below a physical denial can reopen it.
fn validate_mount_source(
    policy: &FileSystemSandboxPolicy,
    cwd: &Path,
    physical_denials: &BTreeSet<PathBuf>,
    source: &Path,
    access: FileSystemAccessMode,
) -> Result<()> {
    // A pinned read alias only passes its UTF-8 destination to bubblewrap.
    // Keep rejecting overlap in either direction: an ancestor requires a
    // policy check, and a descendant needs a representable physical mask.
    if source.to_str().is_none()
        && physical_denials
            .iter()
            .any(|denied| denied.starts_with(source) || source.starts_with(denied))
    {
        return Err(CodexErr::Fatal(format!(
            "mount source must be valid UTF-8: {source:?}"
        )));
    }
    if let Some(denied) = source.ancestors().find(|p| physical_denials.contains(*p))
        && !policy.allows_reopening(cwd, source, denied, access)
    {
        return Err(CodexErr::Fatal(format!(
            "sandbox cannot mount {} with {access} access beneath denied path {}",
            source.display(),
            denied.display()
        )));
    }
    Ok(())
}

// Record the effect of the bind and mask any daemon sockets it exposes before
// policy deny masks can hide their parents. Use the destination for read-root aliases.
fn finish_bind(
    args: &mut Vec<Mount>,
    proc_self_fd_access: &mut ProcAccess,
    source: &Path,
    mount_root: &Path,
    daemon_directories: &BTreeSet<PathBuf>,
) -> Result<()> {
    if mount_root == Path::new("/") || mount_root == Path::new("/proc") {
        *proc_self_fd_access = ProcAccess::Inherited;
    } else {
        proc_self_fd_access.mask(mount_root);
        proc_self_fd_access.mask(source);
    }
    for daemon_directory in daemon_directories {
        if source.starts_with(daemon_directory) {
            return Err(CodexErr::Fatal(
                "app-server socket directory cannot be a sandbox mount root".to_string(),
            ));
        }
        if let Ok(relative) = daemon_directory.strip_prefix(source) {
            let destination = mount_root.join(relative);
            proc_self_fd_access.mask(&destination);
            // A lossy conversion could mask a different path and expose the socket.
            let destination = destination
                .to_str()
                .ok_or_else(|| {
                    CodexErr::Fatal("app-server socket mask path must be valid UTF-8".to_string())
                })?
                .to_string();
            args.extend([
                Op::Tmpfs(Some(0)).at(&destination),
                Op::RemountReadOnly.at(destination),
            ]);
        }
    }
    Ok(())
}

/// Snapshot deny-glob matches and their canonical targets for bubblewrap masks.
/// Glob overrides are relative to each pattern's static search root.
pub fn expand_unreadable_globs(
    patterns: &[String],
    cwd: &Path,
    max_depth: Option<usize>,
) -> Result<Vec<AbsolutePathBuf>> {
    expand_globs(patterns, cwd, max_depth, MountPlanning::Launch)
}

fn expand_globs(
    patterns: &[String],
    cwd: &Path,
    max_depth: Option<usize>,
    planning: MountPlanning<'_>,
) -> Result<Vec<AbsolutePathBuf>> {
    if patterns.is_empty() || max_depth == Some(0) {
        return Ok(Vec::new());
    }

    // Group each pattern by the static path prefix before its first glob
    // metacharacter. That keeps scans narrow, avoids searching from `/`, and
    // lets one walk handle all patterns under the same root.
    let mut patterns_by_search_root: BTreeMap<AbsolutePathBuf, Vec<String>> = BTreeMap::new();
    for pattern in patterns {
        planning.check_cancelled()?;
        let Some((search_root, glob)) = split_glob_pattern(pattern, cwd) else {
            return Err(CodexErr::Fatal(format!(
                "unreadable glob `{pattern}` cannot be safely expanded; use a pattern with a non-root directory prefix"
            )));
        };
        // Follow symlink roots, but never discard a deny because inspecting its
        // search root failed. Only absent or non-directory roots have no matches.
        match fs::metadata(search_root.as_path()) {
            Ok(metadata) if metadata.is_dir() => {
                patterns_by_search_root
                    .entry(search_root)
                    .or_default()
                    .push(glob);
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => {
                return Err(CodexErr::Fatal(format!(
                    "failed to inspect unreadable glob search root {}: {err}",
                    search_root.display()
                )));
            }
        }
    }

    // Record both the logical match and any canonical symlink target. The bwrap
    // overlay needs the resolved target to prevent a readable symlink path from
    // bypassing an unreadable glob match.
    let mut expanded_paths = BTreeSet::new();
    for (search_root, globs) in patterns_by_search_root {
        let paths = glob_files(search_root.as_path(), &globs, max_depth, planning)?;
        for path in paths {
            planning.check_cancelled()?;
            if let Some(target) = canonical_target_if_symlinked_path(path.as_path()) {
                expanded_paths.insert(AbsolutePathBuf::from_absolute_path_checked(target)?);
            }
            expanded_paths.insert(path);
            if expanded_paths.len() > MAX_UNREADABLE_GLOB_MATCHES {
                return Err(CodexErr::Fatal(format!(
                    "unreadable glob expansion for {} matched more than {MAX_UNREADABLE_GLOB_MATCHES} paths",
                    search_root.display()
                )));
            }
        }
    }

    Ok(expanded_paths.into_iter().collect())
}

fn split_glob_pattern(pattern: &str, cwd: &Path) -> Option<(AbsolutePathBuf, String)> {
    // Resolve relative patterns once, then split at the first glob
    // metacharacter. The prefix becomes the search root and the suffix stays as
    // the file glob. Root-level glob scans are intentionally skipped because
    // they are too broad for startup-time sandbox construction.
    let absolute_pattern = AbsolutePathBuf::resolve_path_against_base(pattern, cwd);
    let pattern = absolute_pattern.to_string_lossy();
    let first_glob_index = pattern
        .char_indices()
        .find_map(|(index, ch)| matches!(ch, '*' | '?' | '[' | ']').then_some(index))?;
    let static_prefix = &pattern[..first_glob_index];
    if static_prefix.is_empty() || static_prefix == "/" {
        return None;
    }
    let search_root_end = if static_prefix.ends_with('/') {
        static_prefix.len() - 1
    } else {
        static_prefix.rfind('/').unwrap_or(0)
    };
    let search_root = if search_root_end == 0 {
        PathBuf::from("/")
    } else {
        PathBuf::from(&pattern[..search_root_end])
    };
    let search_root = AbsolutePathBuf::from_absolute_path_checked(search_root).ok()?;
    let glob = pattern[search_root_end + 1..].to_string();
    (!glob.is_empty()).then_some((search_root, glob))
}

fn glob_files(
    search_root: &Path,
    globs: &[String],
    max_depth: Option<usize>,
    planning: MountPlanning<'_>,
) -> Result<Vec<AbsolutePathBuf>> {
    let mut builder = OverrideBuilder::new(search_root);
    builder.allow_unclosed_class(/*yes*/ true);
    for glob in globs {
        // Anchor to the scan root; this also keeps leading `#` and `!` literal.
        let mut glob = format!("/{glob}");
        if glob.ends_with(' ') && !glob.ends_with("\\ ") {
            glob.insert(glob.len() - 1, '\\');
        }
        builder.add(&glob).map_err(|err| {
            CodexErr::Fatal(format!(
                "unreadable glob pattern is invalid for {}: {err}",
                search_root.display()
            ))
        })?;
    }
    let overrides = builder.build().map_err(|err| {
        CodexErr::Fatal(format!(
            "unreadable glob matcher failed for {}: {err}",
            search_root.display()
        ))
    })?;

    let paths = Mutex::new(Ok(Vec::new()));

    let rechecking = matches!(planning, MountPlanning::Reuse { .. });
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(12);
    // Include hidden and ignored files, and follow explicit symlink roots.
    // Skip child symlinks and only return regular files.
    let mut walker = ignore::WalkBuilder::new(search_root);
    walker
        .standard_filters(/*yes*/ false)
        .follow_links(/*yes*/ false)
        .max_depth(max_depth)
        .threads(threads);
    // Match after polling cancellation so a directory full of nonmatches
    // cannot hide the entire walk inside a single iterator step.
    if !rechecking {
        walker.overrides(overrides.clone());
    }
    let visit = |entry: std::result::Result<ignore::DirEntry, ignore::Error>| {
        let path = match (planning.check_cancelled(), entry) {
            (Err(err), _) => Err(err),
            (Ok(()), Ok(entry)) => {
                if !entry.file_type().is_some_and(|kind| kind.is_file())
                    || (rechecking
                        && overrides
                            .matched(entry.path(), /*is_dir*/ false)
                            .is_ignore())
                {
                    return WalkState::Continue;
                }
                AbsolutePathBuf::from_absolute_path_checked(entry.into_path())
                    .map_err(CodexErr::from)
            }
            (Ok(()), Err(err)) => Err(CodexErr::Fatal(format!(
                "failed to enumerate unreadable glob paths under {}: {err}",
                search_root.display()
            ))),
        };
        let Ok(mut paths) = paths.lock() else {
            return WalkState::Quit;
        };
        match path {
            Ok(path) => {
                if let Ok(matches) = &mut *paths {
                    if matches.len() == MAX_UNREADABLE_GLOB_MATCHES {
                        *paths = Err(CodexErr::Fatal(format!(
                            "unreadable glob expansion for {} matched more than {MAX_UNREADABLE_GLOB_MATCHES} paths",
                            search_root.display()
                        )));
                        return WalkState::Quit;
                    }
                    matches.push(path);
                }
            }
            Err(err) => {
                *paths = Err(err);
                return WalkState::Quit;
            }
        }
        WalkState::Continue
    };
    if threads == 1 {
        for entry in walker.build() {
            if visit(entry) == WalkState::Quit {
                break;
            }
        }
    } else {
        walker.build_parallel().run(|| Box::new(&visit));
    }
    paths
        .into_inner()
        .map_err(|_| CodexErr::Fatal("unreadable glob scan result mutex poisoned".to_string()))?
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn path_depth(path: &Path) -> usize {
    path.components().count()
}

fn canonical_target_if_symlinked_path(path: &Path) -> Option<PathBuf> {
    // Return the fully resolved target only when some path component is a
    // symlink. Callers use this to bind/mask the real filesystem location while
    // leaving ordinary paths in their logical form.
    let mut current = PathBuf::new();
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::RootDir => {
                current.push(Path::new("/"));
                continue;
            }
            Component::CurDir => continue,
            Component::ParentDir => {
                current.pop();
                continue;
            }
            Component::Normal(part) => current.push(part),
            Component::Prefix(_) => continue,
        }

        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(_) => return None,
        };
        if metadata.file_type().is_symlink() {
            let target = fs::canonicalize(path).ok()?;
            if target.as_path() == path {
                return None;
            }
            return Some(target);
        }
    }
    None
}

fn append_mount_target_parent_dir_args(args: &mut Vec<Mount>, mount_target: &Path, anchor: &Path) {
    let mount_target_dir = if mount_target.is_dir() {
        mount_target
    } else if let Some(parent) = mount_target.parent() {
        parent
    } else {
        return;
    };
    let mut mount_target_dirs: Vec<PathBuf> = mount_target_dir
        .ancestors()
        .take_while(|path| *path != anchor)
        .map(Path::to_path_buf)
        .collect();
    mount_target_dirs.reverse();
    for mount_target_dir in mount_target_dirs {
        args.push(Op::Dir(None).at(mount_target_dir));
    }
}

fn check_mask_ancestors(missing: &HashSet<PathBuf>, masks: &[Mount]) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }
    // A missing parent needs a mask at or above it. A deeper mask means
    // the directory reappeared after we skipped its bind and is movable.
    for mask in masks {
        if matches!(mask.op, Op::FileMask | Op::EmptyFile | Op::Tmpfs(_))
            && let Some(dir) = mask.dest.ancestors().skip(1).find(|p| missing.contains(*p))
        {
            return Err(CodexErr::Fatal(format!("mount ancestor changed: {dir:?}")));
        }
    }
    Ok(())
}

/// Use the chosen mount source for both the mask and the directories that keep
/// it in place. A logical root such as TMPDIR may have been retargeted by now.
fn plan_read_only_mount(
    root: &WritableRoot,
    mount_root: &Path,
    path: &Path,
    lookup: impl Fn(&Path) -> io::Result<Option<rustix::fs::FileType>>,
    parents: &mut BTreeSet<PathBuf>,
    missing_parents: &mut HashSet<PathBuf>,
) -> Result<PathBuf> {
    let target = match path.strip_prefix(&root.root) {
        Ok(suffix) if !suffix.as_os_str().is_empty() => mount_root.join(suffix),
        Ok(_) => mount_root.to_owned(),
        Err(_) => path.to_owned(),
    };
    let suffix = target.strip_prefix(mount_root).unwrap_or(&target);
    if suffix.to_str().is_none() {
        return Err(CodexErr::Fatal(
            "sandbox read-only mount path must be valid UTF-8".into(),
        ));
    }
    // Find the first missing entry in the tree Bubblewrap will mount.
    // A lookup by host name could see a replacement and omit an ancestor bind.
    let mut mask = target.as_path();
    for path in target.ancestors() {
        let Some(kind) = lookup(path)? else {
            mask = path;
            continue;
        };
        // A concurrent launch can already be masking a missing parent with a file.
        if path != target && kind != rustix::fs::FileType::Directory {
            if crate::linux_run_main::active_synthetic_target(path).is_none() {
                return Err(io::Error::from(rustix::io::Errno::NOTDIR).into());
            }
            mask = path;
        }
        break;
    }
    for dir in mask.ancestors().skip(1) {
        let Ok(suffix) = dir.strip_prefix(mount_root) else {
            break;
        };
        if suffix.as_os_str().is_empty() {
            break;
        }
        if root.is_path_writable(&root.root.as_path().join(suffix)) {
            parents.insert(dir.to_owned());
        }
    }
    if mask == target {
        return Ok(target);
    }
    missing_parents.insert(mask.to_owned());
    Ok(mask.to_owned())
}

/// Append mounts for a read-only path after writable-symlink validation.
fn append_read_only_subpath_args(
    bwrap_args: &mut BwrapArgs,
    sources: &mut MountSources,
    subpath: &Path,
    allowed_write_paths: &[PathBuf],
    daemon_directories: &BTreeSet<PathBuf>,
) -> Result<()> {
    if let Some(metadata) = transient_empty_metadata_path(subpath)
        && is_within_allowed_write_paths(subpath, allowed_write_paths)
    {
        // Another concurrent bwrap setup can leave an empty mount target at
        // a missing metadata path. Treat it like the missing case instead of
        // binding that transient host path as the stable source.
        let target = match metadata {
            EmptyProtectedMetadataPath::File(metadata) => {
                SyntheticMountTarget::existing_empty_file(subpath, &metadata)
            }
            EmptyProtectedMetadataPath::Directory(metadata) => {
                SyntheticMountTarget::existing_empty_directory(subpath, &metadata)
            }
        };
        sources.mask_empty(bwrap_args, target);
        return Ok(());
    }

    let metadata = if let Ok(metadata) = fs::metadata(subpath) {
        metadata
    } else if let Some(missing) = find_first_non_existent_component(subpath) {
        if sources
            .covering(subpath, &bwrap_args.mounts)
            .is_some_and(|bind| bind.dest.starts_with(&missing))
        {
            return Err(CodexErr::Fatal(format!(
                "read-only mount source moved: {subpath:?}"
            )));
        }
        if is_within_allowed_write_paths(&missing, allowed_write_paths) {
            let target = if missing.file_name().is_some_and(is_protected_metadata_name) {
                SyntheticMountTarget::missing_empty_directory(&missing)
            } else {
                SyntheticMountTarget::missing(&missing)
            };
            sources.mask_empty(bwrap_args, target);
        }
        return Ok(());
    } else {
        // Another launch created the placeholder during the walk. Register it
        // like any existing file, or fail closed if it disappeared again.
        fs::metadata(subpath)?
    };

    if is_within_allowed_write_paths(subpath, allowed_write_paths) {
        // A metadata link can leave a placeholder with any name. Register its
        // inode for concurrent cleanup, but keep real empty files live through the bind.
        if metadata.is_file() && metadata.len() == 0 && !subpath.is_symlink() {
            bwrap_args
                .synthetic_mount_targets
                .push(SyntheticMountTarget::existing_empty_file(
                    subpath, &metadata,
                ));
        }
        let source = sources.pin(subpath)?;
        // This carveout was validated beneath the physical writable root. A new
        // symlink must not turn the read-only bind into a grant to another tree.
        if source.path != subpath {
            return Err(CodexErr::Fatal(format!(
                "read-only mount source changed: {subpath:?}"
            )));
        }
        let bind = Op::Read(Source::Fd(Arc::clone(&source.file))).at(subpath);
        sources.bind(&mut bwrap_args.mounts, bind)?;
        finish_bind(
            &mut bwrap_args.mounts,
            &mut bwrap_args.proc_self_fd_access,
            subpath,
            subpath,
            daemon_directories,
        )?;
    }
    Ok(())
}

fn mask_denial(
    sources: &mut MountSources,
    bwrap_args: &mut BwrapArgs,
    unreadable_root: &Path,
    allowed_write_paths: &[PathBuf],
) -> Result<()> {
    use rustix::fs::Access;
    use rustix::fs::AtFlags;
    use rustix::io::Errno;

    validate_unreadable_root(unreadable_root, allowed_write_paths)?;
    // Missing siblings can share a sealed parent, including an automatic
    // metadata mask. Only synthetic mounts hide future children. Live
    // read-only binds can still gain new children on the host.
    let covering = sources.covering(unreadable_root, &bwrap_args.mounts);
    if let Some(mount) = covering
        && mount.dest != unreadable_root
        && matches!(mount.op, Op::EmptyFile | Op::Tmpfs(_))
    {
        return Ok(());
    }
    let Some(kind) = sources.file_type(unreadable_root, &bwrap_args.mounts)? else {
        let mut missing = unreadable_root;
        while let Some(parent) = missing.parent() {
            if sources.file_type(parent, &bwrap_args.mounts)?.is_some() {
                // A peer may already have reserved the parent as a file.
                // For a directory, keep the ancestor bind and mask only the child.
                if let Some(target) = crate::linux_run_main::active_synthetic_target(parent)
                    && target.kind() == SyntheticMountTargetKind::EmptyFile
                {
                    sources.mask_empty(bwrap_args, target);
                    return Ok(());
                }
                break;
            }
            missing = parent;
        }
        if is_within_allowed_write_paths(missing, allowed_write_paths) {
            if missing.to_str().is_none() {
                return Err(CodexErr::Fatal(
                    "missing deny mount path must be valid UTF-8".into(),
                ));
            }
            // An owner could chmod the parent. Even a non-owner could move it
            // by renaming an unmounted ancestor. Check the pinned directory
            // itself and distinguish a missing name from a dangling symlink.
            if let Some(Mount {
                dest,
                op: Op::Read(Source::Fd(dir)) | Op::Write(Source::Fd(dir)),
            }) = covering
                && missing.parent() == Some(dest.as_path())
                && let Some(name) = missing.file_name()
                && dir.metadata()?.uid() != rustix::process::geteuid().as_raw()
                && matches!(
                    rustix::fs::statat(dir.as_ref(), name, AtFlags::SYMLINK_NOFOLLOW),
                    Err(Errno::NOENT)
                )
                && matches!(
                    rustix::fs::accessat(
                        dir.as_ref(),
                        ".",
                        Access::WRITE_OK | Access::EXEC_OK,
                        AtFlags::EACCESS,
                    ),
                    Err(Errno::ACCESS | Errno::ROFS)
                )
                // Another bind can be writable or map the owner to the caller.
                && crate::daemon_mounts::has_single_mount_path(dir, missing).unwrap_or(false)
                && dest.ancestors().skip(1).all(|path| {
                    path.parent().is_none()
                        || sources
                            .covering(path, &bwrap_args.mounts)
                            .is_some_and(|mount| mount.dest == path)
                })
            {
                // This live bind can still expose later host creations.
                return Ok(());
            }
            // A missing ancestor must remain a directory. A file there can
            // make concurrent sandbox setup fail with ENOTDIR while walking
            // to a denied child.
            let target = if missing == unreadable_root {
                SyntheticMountTarget::missing(missing)
            } else {
                SyntheticMountTarget::missing_empty_directory(missing)
            };
            sources.mask_empty(bwrap_args, target);
        }
        return Ok(());
    };

    append_existing_unreadable_path_args(bwrap_args, unreadable_root, allowed_write_paths, kind)
}

fn validate_unreadable_root(unreadable_root: &Path, allowed_write_paths: &[PathBuf]) -> Result<()> {
    if let Some(symlink) =
        first_writable_symlink_component_in_path(unreadable_root, allowed_write_paths)
    {
        /*
         * Deny-read masks must fail closed when the protected path crosses a
         * symlink that remains writable to the sandboxed process. Resolving and
         * masking the symlink's current target is a TOCTTOU snapshot: bwrap would
         * protect the old target while the logical path could later point
         * somewhere else.
         */
        return Err(CodexErr::Fatal(format!(
            "cannot enforce sandbox deny-read path {} because it crosses writable symlink {}",
            unreadable_root.display(),
            symlink.display()
        )));
    }

    Ok(())
}

fn append_existing_unreadable_path_args(
    bwrap_args: &mut BwrapArgs,
    unreadable_root: &Path,
    allowed_write_paths: &[PathBuf],
    kind: rustix::fs::FileType,
) -> Result<()> {
    let is_directory = kind == rustix::fs::FileType::Directory;

    if is_directory {
        bwrap_args.proc_self_fd_access.mask(unreadable_root);
        let mut writable_descendants: Vec<&Path> = allowed_write_paths
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| *path != unreadable_root && path.starts_with(unreadable_root))
            .collect();
        // Execute-only perms let the process traverse into explicitly
        // re-opened writable descendants while still hiding the denied
        // directory contents. Plain denied directories with no writable child
        // mounts stay at `000`.
        let mode = if writable_descendants.is_empty() {
            0
        } else {
            0o111
        };
        let mask = Op::Tmpfs(Some(mode)).at(unreadable_root);
        bwrap_args.mounts.push(mask);
        // Recreate any writable descendants inside the tmpfs before remounting
        // the denied parent read-only. Otherwise bubblewrap cannot mkdir the
        // nested mount targets after the parent has been frozen.
        writable_descendants.sort_by_key(|path| path_depth(path));
        for writable_descendant in writable_descendants {
            append_mount_target_parent_dir_args(
                &mut bwrap_args.mounts,
                writable_descendant,
                unreadable_root,
            );
        }
        let seal = Op::RemountReadOnly.at(unreadable_root);
        bwrap_args.mounts.push(seal);
        return Ok(());
    }

    bwrap_args.proc_self_fd_access.mask(unreadable_root);
    bwrap_args.mounts.push(Op::FileMask.at(unreadable_root));
    Ok(())
}

/// Returns true when `path` is under any allowed writable root.
fn is_within_allowed_write_paths(path: &Path, allowed_write_paths: &[PathBuf]) -> bool {
    allowed_write_paths
        .iter()
        .any(|root| path.starts_with(root))
}

enum EmptyProtectedMetadataPath {
    File(Metadata),
    Directory(Metadata),
}

fn transient_empty_metadata_path(path: &Path) -> Option<EmptyProtectedMetadataPath> {
    if !path.file_name().is_some_and(is_protected_metadata_name) {
        return None;
    }

    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_file() && metadata.len() == 0 {
        return Some(EmptyProtectedMetadataPath::File(metadata));
    }

    if metadata.file_type().is_dir() && directory_is_empty(path) {
        return Some(EmptyProtectedMetadataPath::Directory(metadata));
    }

    None
}

fn directory_is_empty(path: &Path) -> bool {
    let Ok(mut entries) = fs::read_dir(path) else {
        return false;
    };
    entries.next().is_none()
}

fn first_writable_symlink_component_in_path(
    target_path: &Path,
    allowed_write_paths: &[PathBuf],
) -> Option<PathBuf> {
    /*
     * Walk the logical path and report the first symlink component that lives
     * under a writable root. These symlinks are mutable from inside the sandbox,
     * so any mount or mask based on their resolved target would be racing a path
     * the sandboxed process can change.
     */
    let mut current = PathBuf::new();

    for component in target_path.components() {
        use std::path::Component;
        match component {
            Component::RootDir => {
                current.push(Path::new("/"));
                continue;
            }
            Component::CurDir => continue,
            Component::ParentDir => {
                current.pop();
                continue;
            }
            Component::Normal(part) => current.push(part),
            Component::Prefix(_) => continue,
        }

        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(_) => break,
        };

        if metadata.file_type().is_symlink()
            && is_within_allowed_write_paths(&current, allowed_write_paths)
        {
            return Some(current);
        }
    }

    None
}

/// Find the first missing path component while walking `target_path`.
///
/// Mounting `/dev/null` on the first missing component prevents the sandboxed
/// process from creating the protected path hierarchy.
fn find_first_non_existent_component(target_path: &Path) -> Option<PathBuf> {
    let mut current = PathBuf::new();

    for component in target_path.components() {
        use std::path::Component;
        match component {
            Component::RootDir => {
                current.push(Path::new("/"));
                continue;
            }
            Component::CurDir => continue,
            Component::ParentDir => {
                current.pop();
                continue;
            }
            Component::Normal(part) => current.push(part),
            Component::Prefix(_) => continue,
        }

        if !current.exists() {
            return Some(current);
        }
    }

    None
}

#[cfg(test)]
#[path = "bwrap_wslg_tests.rs"]
mod wslg_tests;

#[cfg(test)]
#[path = "bwrap_tests.rs"]
mod tests;
