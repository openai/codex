//! Validate the complete Bubblewrap mount view before reusing a read helper.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::bwrap::BwrapArgs;
use crate::bwrap::BwrapOptions;
use crate::bwrap::WSL_INTEROP_DIR;
use crate::bwrap::WSLG_DISTRO_ROOT;
use crate::bwrap::create_filesystem_plan;
use crate::daemon_mounts::DaemonMasks;
use crate::linux_run_main::LinuxSandboxCommand;
use clap::Parser;
use codex_protocol::protocol::FileSystemSandboxPolicy;
use rustix::fs::AtFlags;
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
    flags: Vec<String>,
    targets: BTreeMap<PathBuf, MountTarget>,
}

#[derive(PartialEq, Eq, Serialize)]
struct MountTarget {
    resolved: PathBuf,
    dev: u64,
    ino: u64,
    // File and directory masks can outlive the entry they originally covered.
    masked_change: Option<(i64, i64)>,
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
        let checks = self.snapshot.checks()?;
        serde_json::to_vec(&checks).ok()
    }

    /// Resolve the current helper view using the launcher's own plan.
    pub fn prepare(command: &[String], previous: Option<&Arc<Self>>) -> Option<Arc<Self>> {
        let previous = previous.filter(|cached| cached.launch.command == command);
        let distro = Path::new(WSLG_DISTRO_ROOT);
        let mask_wslg_distro = crate::wslg::is_duplicate_root(distro).ok()?;
        let launch = if let Some(previous) = previous {
            Arc::clone(&previous.launch)
        } else {
            let args = LinuxSandboxCommand::try_parse_from(command).ok()?;
            if args.use_legacy_landlock {
                return None;
            }
            let permissions = args.permission_profile?;
            let policy = permissions.profile.file_system_sandbox_policy();
            // Writable roots require reading workspace-controlled Git metadata.
            // Leave that work in the one-shot sandbox launcher.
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
        let options = BwrapOptions {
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
            previous.map(|cached| &cached.snapshot.masks),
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

#[derive(Serialize, Deserialize)]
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
        let masks = plan
            .args
            .windows(3)
            .filter_map(|args| match args[0].as_str() {
                "--ro-bind-data" => Some(Path::new(&args[2])),
                "--tmpfs" if args[1] != "/" => Some(Path::new(&args[1])),
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        let mut targets = BTreeMap::new();
        for arg in &plan.args {
            let path = Path::new(arg);
            if path.is_absolute() && !targets.contains_key(path) {
                let resolved = fs::canonicalize(path).ok()?;
                let metadata = fs::metadata(&resolved).ok()?;
                targets.insert(
                    path.to_owned(),
                    MountTarget {
                        resolved,
                        dev: metadata.dev(),
                        ino: metadata.ino(),
                        masked_change: masks
                            .contains(path)
                            .then(|| (metadata.ctime(), metadata.ctime_nsec())),
                    },
                );
            }
        }
        Some(Self {
            flags: plan.args.clone(),
            targets,
            masks: daemon_masks,
        })
    }

    // Only the last overlay at a destination is visible. Reject unknown plan
    // operations so new mount types cannot silently bypass verification.
    fn checks(&self) -> Option<BTreeMap<PathBuf, ExpectedMount>> {
        let mut checks = BTreeMap::new();
        let mut args = self.flags.iter().map(String::as_str);
        let mut permissions = None;
        while let Some(flag) = args.next() {
            let expected = match flag {
                "--bind" | "--bind-try" | "--ro-bind" | "--ro-bind-try" => {
                    let target = self.targets.get(Path::new(args.next()?))?;
                    ExpectedMount::Bind {
                        dev: target.dev,
                        ino: target.ino,
                        read_only: flag.starts_with("--ro-"),
                    }
                }
                "--ro-bind-data" => {
                    args.next()?;
                    permissions = None;
                    ExpectedMount::FileMask
                }
                "--perms" => {
                    permissions = Some(u16::from_str_radix(args.next()?, 8).ok()?);
                    continue;
                }
                "--tmpfs" | "--dev" => ExpectedMount::Tmpfs {
                    permissions: permissions.take(),
                    read_only: false,
                },
                "--proc" => ExpectedMount::Proc,
                "--remount-ro" => {
                    let ExpectedMount::Tmpfs { read_only, .. } =
                        checks.get_mut(Path::new(args.next()?))?
                    else {
                        return None;
                    };
                    *read_only = true;
                    continue;
                }
                "--dir" => {
                    args.next()?;
                    continue;
                }
                _ => return None,
            };
            checks.insert(PathBuf::from(args.next()?), expected);
        }
        Some(checks)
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
