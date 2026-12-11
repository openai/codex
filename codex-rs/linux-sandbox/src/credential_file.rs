//! Keep configured credential names on a private read-only directory tree.
//! Sibling entries are mounted at startup, and existing directory grants stay live.
//! A host-created alias in a live directory can expose the original under another name.

use crate::bwrap::BwrapArgs;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::ReadDenyMatcher;
use rustix::fs::Mode;
use rustix::fs::OFlags;
use rustix::fs::SealFlags;
use rustix::fs::openat;
use rustix::fs::readlinkat;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::RawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;

const MAX_ENTRIES: usize = 512;

fn refuse(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

pub(crate) struct Projection {
    files: BTreeMap<PathBuf, (File, File)>,
    identities: BTreeSet<(u64, u64)>,
    command_env: File,
}

impl Projection {
    pub(crate) fn prepare(
        paths: Vec<PathBuf>,
        sources: Vec<RawFd>,
        replacements: Vec<RawFd>,
        command_env: File,
        policy: &FileSystemSandboxPolicy,
        cwd: &Path,
    ) -> io::Result<Self> {
        let descriptors: BTreeSet<_> = sources.iter().chain(&replacements).copied().collect();
        if paths.is_empty()
            || paths.len() != sources.len()
            || paths.len() != replacements.len()
            || paths.len() > MAX_ENTRIES
            || descriptors.len() != paths.len() * 2
            || descriptors
                .iter()
                .any(|&fd| fd <= 2 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0)
        {
            return Err(refuse("invalid credential file descriptors"));
        }
        for fd in 0..=2 {
            let meta = fs::metadata(format!("/proc/self/fd/{fd}"))?;
            let kind = meta.file_type();
            if !(kind.is_fifo()
                || (kind.is_char_device()
                    && (meta.rdev() == libc::makedev(1, 3) || unsafe { libc::isatty(fd) } == 1)))
            {
                return Err(refuse(
                    "unsupported standard descriptor for credential projection",
                ));
            }
        }
        restrict_descriptors()?;
        let mut identities = BTreeSet::new();
        let denied =
            ReadDenyMatcher::try_new_for_local_paths(policy, cwd).map_err(io::Error::other)?;
        let mut files = BTreeMap::new();
        for ((path, source_fd), masked_fd) in paths.into_iter().zip(sources).zip(replacements) {
            // SAFETY: the trusted launcher transfers each validated descriptor exactly once.
            let source = unsafe { File::from_raw_fd(source_fd) };
            let received = unsafe { File::from_raw_fd(masked_fd) };
            let opened = source.metadata()?;
            let current = fs::symlink_metadata(&path)?;
            if !opened.is_file()
                || opened.nlink() != 1
                || !current.is_file()
                || (opened.dev(), opened.ino()) != (current.dev(), current.ino())
                || path.canonicalize()?.as_os_str() != path.as_os_str()
                || path.starts_with("/proc")
                || path.starts_with("/dev")
                || denied
                    .as_ref()
                    .is_some_and(|matcher| matcher.is_local_path_read_denied(&path))
                || policy.resolve_access_for_local_path_with_cwd(&path, cwd)
                    != FileSystemAccessMode::Read
                || path
                    .ancestors()
                    .any(|ancestor| policy.can_write_local_path_with_cwd(ancestor, cwd))
            {
                return Err(refuse(
                    "credential requires a canonical, singly linked file with read-only ancestors",
                ));
            }
            if crate::daemon_mounts::credential_file_mount_paths(&source, &path)?.len() != 1 {
                return Err(refuse("credential file has an alternate host mount"));
            }
            identities.insert((opened.dev(), opened.ino()));

            let required = SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW;
            let meta = received.metadata()?;
            if !meta.is_file()
                || !rustix::fs::fcntl_get_seals(&received)?.contains(required)
                || rustix::fs::fcntl_getfl(&received)? & OFlags::ACCMODE != OFlags::RDONLY
                || (meta.dev(), meta.ino()) == (opened.dev(), opened.ino())
            {
                return Err(refuse(
                    "credential requires distinct sealed read-only contents",
                ));
            }
            // Give bwrap an offset independent of the producer's copy.
            let masked = File::open(format!("/proc/self/fd/{masked_fd}"))?;
            if files.insert(path, (source, masked)).is_some() {
                return Err(refuse("duplicate projected credential path"));
            }
        }
        Ok(Self {
            files,
            identities,
            command_env,
        })
    }

    pub(crate) fn apply(mut self, args: &mut BwrapArgs) -> io::Result<()> {
        let separator = args
            .args
            .iter()
            .position(|arg| arg == "--")
            .ok_or_else(|| refuse("missing bubblewrap command separator"))?;
        let mounts = &args.args[..separator];
        let root = mounts
            .windows(3)
            .position(|args| args == ["--ro-bind", "/", "/"])
            .ok_or_else(|| refuse("credential projection requires a read-only root bind"))?;

        let parents: BTreeSet<PathBuf> = self
            .files
            .keys()
            .flat_map(|path| path.ancestors().skip(1))
            .map(Path::to_owned)
            .collect();
        // No later host bind may reopen a protected subtree, including through a
        // symlink or a differently named destination. Pin the checked object.
        let mut remaining = &mut args.args[root + 3..separator];
        while let Some((op, rest)) = remaining.split_first_mut() {
            remaining = rest;
            let file: &File = match op.as_str() {
                "--bind" | "--ro-bind" => {
                    let file = File::from(rustix::fs::open(
                        remaining[0].as_str(),
                        OFlags::PATH | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?);
                    op.push_str("-fd");
                    remaining[0] = file.as_raw_fd().to_string();
                    args.preserved_files.push_mut(file)
                }
                "--bind-fd" => {
                    // The planner already pinned this writable ancestor. Check that same object.
                    let fd = remaining[0]
                        .parse::<RawFd>()
                        .map_err(|_| refuse("invalid bind descriptor"))?;
                    args.preserved_files
                        .iter()
                        .find(|file| file.as_raw_fd() == fd)
                        .ok_or_else(|| refuse("missing bind descriptor"))?
                }
                "--ro-bind-data" => continue,
                op if op.starts_with("--") && op.contains("bind") => {
                    return Err(refuse("unsupported bind in credential projection"));
                }
                _ => continue,
            };
            let resolved = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            let dest = Path::new(&remaining[1]);
            let meta = file.metadata()?;
            if self.identities.contains(&(meta.dev(), meta.ino()))
                || self
                    .files
                    .keys()
                    .any(|path| path.starts_with(&resolved) || path.starts_with(dest))
            {
                return Err(refuse(
                    "overlapping bind exposes a projected credential path",
                ));
            }
            remaining = &mut remaining[2..];
        }

        args.args.splice(
            separator + 2..separator + 2,
            [
                "--verify-credential-procfs".into(),
                "--credential-file-command-env-fd".into(),
                self.command_env.as_raw_fd().to_string(),
            ],
        );
        args.preserved_files.push(self.command_env);
        let mut tree = vec!["--tmpfs".to_owned(), "/".to_owned()];
        let mut pending = vec![(PathBuf::from("/"), File::open("/")?)];
        let mut count = 0;
        while let Some((dir, directory)) = pending.pop() {
            for entry in fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))? {
                count += 1;
                if count > MAX_ENTRIES {
                    return Err(refuse("too many entries along credential paths"));
                }
                let name = entry?.file_name();
                let path = dir.join(&name);
                let destination = path
                    .to_str()
                    .ok_or_else(|| refuse("non-UTF-8 sibling path"))?
                    .to_owned();
                if path == Path::new("/dev") || path == Path::new("/proc") {
                    // Both are supplied by fresh bubblewrap mounts after the root.
                    tree.extend(["--dir".into(), destination]);
                    continue;
                }
                let file = File::from(openat(
                    &directory,
                    name.as_os_str(),
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?);
                let meta = file.metadata()?;
                if let Some((source, masked)) = self.files.remove(&path) {
                    let original = source.metadata()?;
                    if (original.dev(), original.ino()) != (meta.dev(), meta.ino())
                        || original.nlink() != 1
                    {
                        return Err(refuse("credential file changed before projection"));
                    }
                    tree.extend([
                        "--perms".into(),
                        "0400".into(),
                        "--ro-bind-data".into(),
                        masked.as_raw_fd().to_string(),
                        destination,
                    ]);
                    args.preserved_files.push(masked);
                } else if self.identities.contains(&(meta.dev(), meta.ino())) {
                    return Err(refuse(
                        "credential file is visible at another installed path",
                    ));
                } else if parents.contains(&path) {
                    if !meta.is_dir() {
                        return Err(refuse("credential ancestor changed before projection"));
                    }
                    tree.extend([
                        "--perms".into(),
                        format!("{:o}", meta.mode() & 0o777),
                        "--dir".into(),
                        destination,
                    ]);
                    pending.push((path, file));
                } else if meta.is_symlink() {
                    let target = readlinkat(&file, "", Vec::new())?;
                    if target.as_bytes().starts_with(b"--") {
                        return Err(refuse("ambiguous sibling symlink target"));
                    }
                    tree.extend([
                        "--symlink".into(),
                        target
                            .to_str()
                            .map_err(|_| refuse("non-UTF-8 sibling symlink"))?
                            .to_owned(),
                        destination,
                    ]);
                } else {
                    tree.extend([
                        "--ro-bind-fd".into(),
                        file.as_raw_fd().to_string(),
                        destination,
                    ]);
                    args.preserved_files.push(file);
                }
            }
        }
        if !self.files.is_empty() {
            return Err(refuse("credential file disappeared before projection"));
        }
        tree.extend(["--remount-ro".into(), "/".into()]);
        args.args.splice(root..root + 3, tree);
        Ok(())
    }
}

// A host procfs mounted at another name can expose host roots and descriptors
// even when /proc itself was replaced. Check the namespace after all binds.
pub(crate) fn verify_procfs() -> io::Result<()> {
    restrict_descriptors()?;
    if std::process::id() != 1 || fs::read_link("/proc/self")? != Path::new("1") {
        return Err(refuse(
            "credential files require fresh PID and proc namespaces",
        ));
    }
    let dev = fs::metadata("/proc")?.dev();
    let expected = format!("{}:{}", libc::major(dev), libc::minor(dev));
    for line in fs::read("/proc/self/mountinfo")?
        .split(|&c| c == b'\n')
        .filter(|line| !line.is_empty())
    {
        let mut fields = line.split(|&c| c == b' ');
        let device = fields
            .nth(2)
            .ok_or_else(|| refuse("invalid mount information"))?;
        let kind = fields
            .skip_while(|&field| field != b"-")
            .nth(1)
            .ok_or_else(|| refuse("invalid mount information"))?;
        if kind == b"proc" && device != expected.as_bytes() {
            return Err(refuse("another PID namespace's procfs is exposed"));
        }
    }
    Ok(())
}

// Keep any unrelated inherited descriptors private from the workload, including
// through /proc/1/fd. Only bwrap's explicit inputs are made inheritable again.
fn restrict_descriptors() -> io::Result<()> {
    codex_process_hardening::disable_process_dumping()?;
    let flags = libc::CLOSE_RANGE_CLOEXEC;
    if unsafe { libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
