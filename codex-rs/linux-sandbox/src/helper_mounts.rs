//! Validate the complete Bubblewrap mount view before reusing a read helper.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::bwrap::BwrapArgs;
use crate::bwrap::BwrapOptions;
use crate::bwrap::MountPlanning;
use crate::bwrap::WSL_INTEROP_DIR;
use crate::bwrap::WSLG_DISTRO_ROOT;
use crate::bwrap::create_filesystem_plan;
use crate::daemon_mounts::DaemonMasks;
use crate::linux_run_main::LinuxSandboxCommand;
use crate::mounts::Op;
use crate::mounts::Source;
use clap::Parser;
use codex_protocol::protocol::FileSystemSandboxPolicy;
use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::Mode;
use rustix::fs::OFlags;
use rustix::fs::StatVfsMountFlags;
use rustix::fs::StatxAttributes;
use rustix::fs::StatxFlags;
use rustix::fs::fstatfs;
use rustix::fs::fstatvfs;
use rustix::fs::open;
use rustix::fs::statx;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

/// Identity of the host objects behind mounts, including masks over existing paths.
#[derive(PartialEq, Eq, Serialize)]
pub(crate) struct MountSnapshot {
    // A recursive bind captures nested mounts. Compare the same mount table
    // used to find daemon aliases, and include its raw bytes in the launch digest.
    #[serde(skip)]
    masks: Arc<DaemonMasks>,
    operations: [u8; 32],
    checks: BTreeMap<PathBuf, ExpectedMount>,
    targets: BTreeMap<PathBuf, MountTarget>,
}

#[derive(PartialEq, Eq, Serialize)]
struct MountTarget {
    resolved: PathBuf,
    dev: u64,
    ino: u64,
    // File and directory masks can outlive the entry they originally covered.
    masked_change: Option<(i64, i64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_mask_parent: Option<(u64, u64)>,
}

/// Cached for the lifetime of a single helper. The command includes the
/// executor-bound policy, which can differ from the caller's original profile.
#[derive(PartialEq, Eq)]
pub struct HelperMounts {
    launch: Arc<MountPolicy>,
    snapshot: MountSnapshot,
}

#[derive(PartialEq, Eq)]
struct MountPolicy {
    policy: FileSystemSandboxPolicy,
    cwd: PathBuf,
    implicit_tmpdir_root: Option<PathBuf>,
    inherit_pid_namespace: bool,
    mount_proc: bool,
    command: Vec<String>,
}

impl HelperMounts {
    /// Bind both launcher and child verification to the same snapshot at startup.
    pub fn configure_launch(&self, command: &mut Vec<String>) -> Option<Vec<u8>> {
        let digest = self.snapshot.digest()?;
        command.insert(1, format!("--expected-helper-mounts={digest}"));
        serde_json::to_vec(&self.snapshot.checks).ok()
    }

    /// Resolve the current helper view using the launcher's own plan.
    pub fn prepare(
        command: &[String],
        previous: Option<&Arc<Self>>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Option<Arc<Self>> {
        if cancelled() {
            return None;
        }
        let previous = previous.filter(|cached| cached.launch.command == command);
        let distro = Path::new(WSLG_DISTRO_ROOT);
        let mask_wslg_distro = crate::wslg::is_duplicate_root(distro).ok()?;
        let launch = if let Some(previous) = previous {
            Arc::clone(&previous.launch)
        } else {
            // Without mount IDs the child cannot verify any plan. Avoid a
            // speculative glob walk followed by the identical one-shot walk.
            mount_id(&statx(CWD, "/", AtFlags::empty(), StatxFlags::MNT_ID).ok()?).ok()?;
            let args = LinuxSandboxCommand::try_parse_from(command).ok()?;
            if args.use_legacy_landlock {
                return None;
            }
            let permissions = args.permission_profile?;
            let policy = permissions.profile.file_system_sandbox_policy();
            if policy.has_full_disk_write_access()
                || policy.entries.iter().any(|entry| entry.access.can_write())
            {
                return None;
            }
            let cwd = args.sandbox_policy_cwd;
            Arc::new(MountPolicy {
                command: command.to_vec(),
                policy,
                implicit_tmpdir_root: permissions.implicit_tmpdir_root.map(Into::into),
                cwd,
                inherit_pid_namespace: args.inherit_pid_namespace,
                mount_proc: !args.no_proc && !args.inherit_pid_namespace,
            })
        };
        // open() uses the lowest free FD across all concurrent preparations.
        let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        let options = BwrapOptions {
            reuse_fd_limit: limit.current.map(|n| n / 2),
            implicit_tmpdir_root: launch.implicit_tmpdir_root.as_deref(),
            inherit_pid_namespace: launch.inherit_pid_namespace,
            mount_proc: launch.mount_proc,
            mask_wsl_interop: Path::new(WSL_INTEROP_DIR).is_dir(),
            mask_wslg_distro,
            ..Default::default()
        };
        let plan = create_filesystem_plan(
            &launch.policy,
            &launch.cwd,
            options,
            MountPlanning::Reuse {
                previous: previous.map(|cached| &cached.snapshot.masks),
                cancelled,
            },
        )
        .ok()?;
        let snapshot = MountSnapshot::from_plan(&plan.args, plan.masks)?;
        if let Some(cached) = previous
            && cached.snapshot == snapshot
        {
            return Some(Arc::clone(cached));
        }
        Some(Arc::new(Self { launch, snapshot }))
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
enum ExpectedMount {
    Bind {
        dev: u64,
        ino: u64,
        read_only: bool,
    },
    FileMask,
    Tmpfs {
        permissions: Option<u16>,
        read_only: bool,
    },
    Proc,
}

impl MountSnapshot {
    pub(crate) fn digest(&self) -> Option<String> {
        let mut hash = Sha256::new();
        hash.update(Sha256::digest(self.masks.mountinfo()));
        serde_json::to_writer(&mut hash, self).ok()?;
        Some(format!("{:x}", hash.finalize()))
    }

    pub(crate) fn from_plan(plan: &BwrapArgs, daemon_masks: Arc<DaemonMasks>) -> Option<Self> {
        // The launch supervisor must remove temporary host entries on exit.
        if !plan.synthetic_mount_targets.is_empty() {
            return None;
        }
        // Include operation order, modes, paths and source identities, never
        // process-local descriptor numbers. Non-UTF-8 paths use one-shot helpers.
        let mut operations = Sha256::new();
        serde_json::to_writer(&mut operations, &plan.mounts).ok()?;
        let mut targets = BTreeMap::new();
        let mut checks = BTreeMap::new();
        for mount in &plan.mounts {
            let path = &mount.dest;
            let resolved = fs::canonicalize(path).ok()?;
            let meta = fs::metadata(&resolved).ok()?;
            let (dev, ino) = (meta.dev(), meta.ino());
            let target = match targets.entry(path.clone()) {
                Entry::Vacant(entry) => entry.insert(MountTarget {
                    resolved,
                    dev,
                    ino,
                    masked_change: None,
                    file_mask_parent: None,
                }),
                Entry::Occupied(entry) => {
                    let target = entry.into_mut();
                    if target.resolved != resolved || (target.dev, target.ino) != (dev, ino) {
                        return None;
                    }
                    target
                }
            };
            if matches!(mount.op, Op::FileMask)
                || (matches!(mount.op, Op::Tmpfs(_)) && path != Path::new("/"))
            {
                target.masked_change = Some((meta.ctime(), meta.ctime_nsec()));
            }
            let expected = match &mount.op {
                Op::Read(source) => {
                    let bound = match source {
                        Source::Path(path) => fs::metadata(path).ok()?,
                        Source::Fd(file) => file.metadata().ok()?,
                    };
                    if (bound.dev(), bound.ino()) != (dev, ino) {
                        return None;
                    }
                    ExpectedMount::Bind {
                        dev: target.dev,
                        ino: target.ino,
                        read_only: true,
                    }
                }
                Op::FileMask => {
                    // Moving a directory containing another hard link into place
                    // preserves the file's inode and ctime. Track the parent identity
                    // without invalidating the helper on unrelated sibling writes.
                    let parent = fs::metadata(target.resolved.parent()?).ok()?;
                    target.file_mask_parent = Some((parent.dev(), parent.ino()));
                    ExpectedMount::FileMask
                }
                Op::Tmpfs(_) | Op::Dev => ExpectedMount::Tmpfs {
                    permissions: mount.op.mode().map(|mode| mode as u16),
                    read_only: false,
                },
                Op::Proc => ExpectedMount::Proc,
                Op::RemountReadOnly => {
                    let ExpectedMount::Tmpfs { read_only, .. } = checks.get_mut(path)? else {
                        return None;
                    };
                    *read_only = true;
                    continue;
                }
                Op::Dir(None) => continue,
                Op::Write(_)
                | Op::SharedMemory
                | Op::EmptyFile
                | Op::Dir(Some(_))
                | Op::Symlink(_)
                | Op::ReadOnlyBytes(_)
                | Op::Data(..) => return None,
            };
            checks.insert(path.clone(), expected);
        }
        Some(Self {
            operations: operations.finalize().into(),
            checks,
            targets,
            masks: daemon_masks,
        })
    }
}

/// Mount IDs are local to this helper's namespace. A path must still resolve
/// to its original mount root even if the host reports the same leaf inode.
pub struct VerifiedMounts(Vec<(PathBuf, u64)>);

impl VerifiedMounts {
    /// Check the actual bind sources and masks after Bubblewrap has mounted them.
    pub fn verify(frame: &[u8]) -> io::Result<Self> {
        let checks: BTreeMap<PathBuf, ExpectedMount> = serde_json::from_slice(frame)?;
        let mut mounts = Vec::with_capacity(checks.len());
        for (path, expected) in checks {
            let fd = open(&path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?;
            let stat = statx(
                &fd,
                "",
                AtFlags::EMPTY_PATH,
                StatxFlags::MNT_ID | StatxFlags::BASIC_STATS,
            )?;
            let read_only =
                || fstatvfs(&fd).map(|fs| fs.f_flag.contains(StatVfsMountFlags::RDONLY));
            let matches = match expected {
                ExpectedMount::Bind {
                    dev,
                    ino,
                    read_only: required,
                } => {
                    libc::makedev(stat.stx_dev_major, stat.stx_dev_minor) == dev
                        && stat.stx_ino == ino
                        && (!required || read_only()?)
                }
                ExpectedMount::FileMask => {
                    stat.stx_mode & libc::S_IFMT as u16 == libc::S_IFREG as u16
                        && stat.stx_size == 0
                        && stat.stx_mode & 0o777 == 0
                        && read_only()?
                }
                ExpectedMount::Tmpfs {
                    permissions,
                    read_only: required,
                } => {
                    fstatfs(&fd)?.f_type == libc::TMPFS_MAGIC
                        && permissions.is_none_or(|mode| stat.stx_mode & 0o777 == mode)
                        && (!required || read_only()?)
                }
                ExpectedMount::Proc => fstatfs(&fd)?.f_type == libc::PROC_SUPER_MAGIC,
            };
            if !matches {
                return Err(io::Error::other("unexpected filesystem helper mount"));
            }
            mounts.push((path, mount_id(&stat)?));
        }
        Ok(Self(mounts))
    }

    /// Check every mount attachment before dispatch, including nested masks.
    pub fn recheck(&self) -> io::Result<()> {
        for (path, expected) in &self.0 {
            let stat = statx(
                rustix::fs::CWD,
                path,
                AtFlags::STATX_DONT_SYNC,
                StatxFlags::MNT_ID,
            )?;
            if mount_id(&stat)? != *expected {
                return Err(io::Error::other("filesystem helper mount moved"));
            }
        }
        Ok(())
    }
}

fn mount_id(stat: &rustix::fs::Statx) -> io::Result<u64> {
    if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0
        || !stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT)
    {
        return Err(io::Error::other(
            "cannot verify filesystem helper mount root",
        ));
    }
    Ok(stat.stx_mnt_id)
}

#[cfg(test)]
#[path = "helper_mounts_tests.rs"]
mod tests;
