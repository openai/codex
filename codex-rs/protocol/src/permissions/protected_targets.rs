//! Protects metadata targets across writable roots and the path entries used to resolve denials.

use super::FileSystemPolicyProjection;
use crate::protocol::WritableRoot;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
#[cfg(target_os = "macos")]
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protection {
    Subtree,
    Entry,
}

/// Keep a failed temp grant read-only even under a broader scratch grant.
/// Linux also cannot pin a symlink inode while its parent stays writable.
pub(super) fn protect_ambient_metadata(
    root: &mut WritableRoot,
    projection: FileSystemPolicyProjection,
) {
    let resolved = protect_metadata_symlink_targets(
        std::slice::from_mut(root),
        projection,
        |_| true,
        std::iter::empty(),
    );
    let cannot_mount = projection == FileSystemPolicyProjection::LinuxMounts
        && root.read_only_subpaths.iter().any(|path| {
            path.as_path()
                .ancestors()
                .take_while(|ancestor| *ancestor != root.root.as_path())
                .any(Path::is_symlink)
        });
    if resolved.is_err() || cannot_mount {
        root.read_only_subpaths = vec![root.root.clone()];
        root.protected_metadata_names.clear();
    }
}

pub(crate) fn metadata_link_paths(
    source: &AbsolutePathBuf,
) -> io::Result<Vec<(AbsolutePathBuf, Protection)>> {
    let directory = source
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .canonicalize()?;
    let link = directory.join(source.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let target = fs::read_link(&link)?;
    // Keep relative targets, including `..` after a symlink, intact until we walk them.
    let target = directory.as_path().join(target);
    protected_link_paths(target, Some(link))
}

pub(super) fn protect_metadata_symlink_targets(
    roots: &mut [WritableRoot],
    projection: FileSystemPolicyProjection,
    is_source: impl Fn(&AbsolutePathBuf) -> bool,
    inherited: impl Iterator<Item = AbsolutePathBuf>,
) -> io::Result<()> {
    let mut protected = Vec::new();
    let projects = roots.iter().filter(|r| is_source(&r.root));
    let local = projects.flat_map(|r| {
        r.protected_metadata_names
            .iter()
            .map(|name| (r.root.join(name), false))
    });
    for (source, retained) in local.chain(inherited.map(|s| (s, true))) {
        let mut paths = Vec::new();
        if retained {
            let parent = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let name = source.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            paths.push((physical_path(&parent)?.join(name), Protection::Subtree));
            if super::is_git_pointer_file(&source)
                && let Some(target) = super::read_gitdir_pointer(&source)?
            {
                paths.extend(protected_link_paths(target, Some(source.clone()))?);
            }
        }
        match fs::symlink_metadata(&source) {
            Ok(meta) if meta.is_symlink() => paths.extend(metadata_link_paths(&source)?),
            Ok(_) => {}
            Err(err) if missing_prefix(&source, &err).is_some() => {}
            Err(err) => return Err(err),
        }

        if !paths.is_empty() {
            protected.push((PathUri::from_abs_path(&source), paths));
        }
    }
    if protected.is_empty() {
        return Ok(());
    }

    let physical_roots = roots
        .iter()
        .map(|r| physical_path(&r.root))
        .collect::<io::Result<Vec<_>>>()?;
    for (root, physical_root) in roots.iter_mut().zip(&physical_roots) {
        // Compare physical paths, but put each exclusion back under the original root.
        // Resolving an alias here can restrict a grant; it never redirects the grant.
        let logical_root = PathUri::from_abs_path(&root.root);
        for (source, paths) in &protected {
            if is_source(&root.root) && logical_root.starts_with(source) {
                // The policy explicitly reopened this part of the protected metadata.
                continue;
            }
            for (path, protection) in paths {
                let suffix = path.strip_prefix(physical_root).ok();
                let exclusion = if let Some(suffix) = suffix {
                    AbsolutePathBuf::from_absolute_path(root.root.as_path().join(suffix))?
                } else if physical_root.starts_with(path) {
                    // A write grant inside a traversal directory cannot replace it.
                    if projection == FileSystemPolicyProjection::LinuxMounts
                        && *protection == Protection::Entry
                        && !physical_roots.iter().any(|r| path.starts_with(r))
                    {
                        continue;
                    }
                    // A grant rooted inside the protected target must not reopen it either.
                    root.root.clone()
                } else {
                    continue;
                };
                match protection {
                    Protection::Entry if projection != FileSystemPolicyProjection::LinuxMounts => {
                        if suffix.is_some() {
                            root.protected_entries.insert(exclusion);
                        }
                        root.protected_entries.insert(path.clone());
                    }
                    // A bind mount must protect the entire root-local subtree to seal its entry.
                    Protection::Entry | Protection::Subtree => {
                        if !root.read_only_subpaths.contains(&exclusion) {
                            root.read_only_subpaths.push(exclusion);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Linked entries and literal denials retained until Seatbelt validates writable roots.
#[cfg(target_os = "macos")]
#[derive(Default)]
pub struct SeatbeltEntries {
    pub protected: BTreeSet<AbsolutePathBuf>,
    denials: Vec<SeatbeltDenial>,
}

#[cfg(target_os = "macos")]
struct SeatbeltDenial {
    named: AbsolutePathBuf,
    target: Option<AbsolutePathBuf>,
    spellings: BTreeSet<AbsolutePathBuf>,
}

#[cfg(target_os = "macos")]
impl SeatbeltEntries {
    /// A grant can reopen a denial only if both its configured name and its
    /// destination are strict descendants. Check every denial independently.
    pub fn allows_grant(&self, name: &AbsolutePathBuf, target: &AbsolutePathBuf) -> bool {
        self.denials.iter().all(|deny| {
            if name.starts_with(&deny.named) {
                name != &deny.named
                    && deny
                        .target
                        .as_ref()
                        .is_some_and(|parent| target != parent && target.starts_with(parent))
            } else {
                !deny
                    .spellings
                    .iter()
                    .any(|path| name.starts_with(path) || target.starts_with(path))
            }
        })
    }
}

#[cfg(target_os = "macos")]
impl super::FileSystemSandboxPolicy {
    /// Resolve literal denials for Seatbelt and return the entries it must protect from
    /// replacement so the next command's policy resolves through the same links.
    pub fn resolve_for_seatbelt(
        &self,
        cwd: &Path,
        scratch: &[AbsolutePathBuf],
    ) -> io::Result<(super::ResolvedFileSystemPermissions, SeatbeltEntries)> {
        let (mut permissions, _) = self.resolve_roots(
            cwd,
            super::RootResolution::Policy {
                projection: FileSystemPolicyProjection::PreserveMutableRoots,
                scratch,
            },
        )?;
        let mut entries = SeatbeltEntries::default();
        let mut denials = BTreeSet::new();
        for path in permissions.unreadable_roots {
            let logical = path.normalize_system_aliases()?;
            let mut spellings = BTreeSet::from([logical.clone()]);
            let mut target = None;
            for (entry, protection) in
                protected_link_paths(path.into_path_buf(), /*metadata_link*/ None)?
            {
                if entry.to_str().is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Seatbelt deny-read paths must be valid UTF-8",
                    ));
                }
                match protection {
                    Protection::Entry => entries.protected.insert(entry),
                    // canonicalize() cannot see through a dangling link.
                    Protection::Subtree => {
                        target = Some(entry.clone());
                        spellings.insert(entry)
                    }
                };
            }
            // A host replacement can stop lookup at any prefix. Deny each physical prefix
            // with its remaining literal suffix as well as the original spelling.
            for prefix in logical.ancestors() {
                match prefix.canonicalize() {
                    Ok(physical) if physical == prefix => break,
                    Ok(physical) => {
                        let suffix = logical.strip_prefix(prefix).map_err(io::Error::other)?;
                        spellings.insert(AbsolutePathBuf::from_absolute_path(
                            physical.as_path().join(suffix),
                        )?);
                    }
                    Err(err) if absent(&err) => {}
                    Err(err) => {
                        return Err(io::Error::new(
                            err.kind(),
                            format!("cannot resolve denied path {}: {err}", prefix.display()),
                        ));
                    }
                }
            }
            denials.extend(spellings.iter().cloned());
            entries.denials.push(SeatbeltDenial {
                named: logical,
                target,
                spellings,
            });
        }
        let mut reads = Vec::with_capacity(permissions.readable_roots.len());
        for root in permissions.readable_roots {
            let name = root.normalize_system_aliases()?;
            let target = name.canonicalize().unwrap_or_else(|_| name.clone());
            if entries.allows_grant(&name, &target) {
                reads.push(target);
            }
        }
        permissions.readable_roots = reads;
        permissions.unreadable_roots = denials.into_iter().collect();
        Ok((permissions, entries))
    }
}

/// Resolve a literal denial on the execution host, retaining any missing suffix.
/// A cycle has no destination that a mount-based sandbox could protect.
pub fn resolve_denied_path(path: &Path) -> io::Result<PathBuf> {
    protected_link_paths(path.to_owned(), /*metadata_link*/ None)?
        .into_iter()
        .find_map(|(path, protection)| {
            (protection == Protection::Subtree).then(|| path.into_path_buf())
        })
        .ok_or_else(|| io::Error::other(format!("cyclic denied path {}", path.display())))
}

/// Keep each symlink in the chain from being retargeted. Metadata protection covers the first
/// missing component. A literal read denial must keep the full suffix so siblings remain readable.
fn protected_link_paths(
    mut target: PathBuf,
    metadata_link: Option<AbsolutePathBuf>,
) -> io::Result<Vec<(AbsolutePathBuf, Protection)>> {
    let literal_denial = metadata_link.is_none();
    let mut unresolved_suffix = PathBuf::new();
    let mut active = Vec::new();
    let mut paths = Vec::new();
    if let Some(link) = metadata_link {
        active.push((link.clone(), PathBuf::new()));
        paths.push((link, Protection::Subtree));
    }
    let mut traversed_parents = Vec::new();
    let mut path = PathBuf::new();
    let mut terminal = Protection::Subtree;
    let destination = 'links: loop {
        // Components discards a trailing slash or `/.`. Both require a directory even when
        // the last component is another symlink. Retain that requirement in its pending suffix.
        let spelling = target.as_os_str().as_encoded_bytes();
        let requires_directory = spelling.ends_with(b"/") || spelling.ends_with(b"/.");
        let unresolved_tail = |path: &Path| match requires_directory {
            true => path.join("."),
            false => path.to_owned(),
        };
        let mut parts = target.components();
        while let Some(part) = parts.next() {
            match part {
                Component::Prefix(_) | Component::RootDir => {
                    path.push(part.as_os_str());
                    continue;
                }
                Component::CurDir => continue,
                Component::ParentDir => {
                    let directory = AbsolutePathBuf::from_absolute_path(&path)?.canonicalize()?;
                    traversed_parents.push(directory);
                    path.pop();
                    continue;
                }
                Component::Normal(name) => path.push(name),
            }
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    // macOS seals top-level aliases such as /tmp -> /private/tmp. Elsewhere
                    // even a symlink directly under a filesystem root can be user-controlled.
                    #[cfg(target_os = "macos")]
                    {
                        let link = AbsolutePathBuf::from_absolute_path(&path)?;
                        let system_path = link.normalize_system_aliases()?;
                        if system_path != link {
                            target = system_path.as_path().join(unresolved_tail(parts.as_path()));
                            continue 'links;
                        }
                    }
                    let next = fs::read_link(&path)?;
                    path.pop();
                    // Normalize the existing parent's spelling, but protect the link itself.
                    let directory = AbsolutePathBuf::from_absolute_path(&path)?.canonicalize()?;
                    let link = AbsolutePathBuf::from_absolute_path(
                        directory.as_path().join(part.as_os_str()),
                    )?;
                    // Re-entering a link while resolving its target is a cycle, even when that
                    // target adds more components. A later independent use of the link is not.
                    if active.iter().any(|(resolving, _)| resolving == &link) {
                        break 'links None;
                    }
                    if paths.len() == 40 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("too many links in protected path {}", link.display()),
                        ));
                    }
                    active.push((link.clone(), unresolved_tail(parts.as_path())));
                    paths.push((link, Protection::Entry));
                    target = directory.as_path().join(next);
                    path.clear();
                    continue 'links;
                }
                Ok(meta) if meta.is_dir() => continue,
                Ok(_) => {
                    if requires_directory
                        || !parts.as_path().as_os_str().is_empty()
                        || active.iter().any(|(_, tail)| !tail.as_os_str().is_empty())
                    {
                        terminal = Protection::Entry;
                    }
                }
                // Keep the resolved prefix and the entire denied suffix. The
                // Linux mount plan rejects inaccessible paths in a live view.
                #[cfg(target_os = "linux")]
                Err(err) if literal_denial && err.kind() == io::ErrorKind::PermissionDenied => {
                    path.pop();
                    unresolved_suffix.push(part.as_os_str());
                }
                Err(err) if absent(&err) => {}
                Err(err) => return Err(err),
            }
            if literal_denial {
                // A host can create a missing directory or replace a file with one.
                // Finish this link's target, then each enclosing link's pending suffix.
                for suffix in std::iter::once(parts.as_path())
                    .chain(active.iter().rev().map(|(_, tail)| tail.as_path()))
                {
                    if suffix.components().any(|part| part == Component::ParentDir) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "cannot resolve parent traversal below an unresolved deny-read target",
                        ));
                    }
                    unresolved_suffix.push(suffix);
                }
            }
            break 'links Some(path);
        }
        // Finish this link's target before walking the remaining path from its resolved directory.
        let Some((_, remaining)) = active.pop() else {
            break Some(path);
        };
        target = remaining;
    };
    if let Some(path) = destination {
        let physical = physical_path(&AbsolutePathBuf::from_absolute_path(path)?)?;
        if literal_denial {
            if terminal == Protection::Entry {
                paths.push((physical.clone(), Protection::Entry));
            }
            // Join the literal suffix before normalizing so a leading `~` stays literal.
            let denied =
                AbsolutePathBuf::from_absolute_path(physical.as_path().join(unresolved_suffix))?;
            paths.push((denied, Protection::Subtree));
        } else {
            paths.push((physical, terminal));
        }
    }
    // A directory traversed by `..` could be replaced with a symlink and redirect the target.
    // Ancestors of an existing carveout, including the metadata link, are already protected.
    for directory in traversed_parents {
        if !paths.iter().any(|(path, _)| path.starts_with(&directory)) {
            paths.push((directory, Protection::Entry));
        }
    }
    Ok(paths)
}

fn absent(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn missing_prefix<'a>(path: &'a Path, err: &io::Error) -> Option<&'a Path> {
    if absent(err) {
        return Some(path);
    }
    if err.kind() != io::ErrorKind::InvalidFilename {
        return None;
    }
    // A full path can exceed PATH_MAX before the kernel reaches a missing directory. Only
    // treat it as missing if a shorter prefix proves it; any other lookup failure stays fatal.
    for prefix in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if let Err(err) = fs::symlink_metadata(prefix) {
            return absent(&err).then_some(prefix);
        }
    }
    None
}

/// A configured writable root can be missing. Resolve its existing prefix for comparison only.
fn physical_path(path: &AbsolutePathBuf) -> io::Result<AbsolutePathBuf> {
    let mut ancestor = path.as_path();
    loop {
        match fs::canonicalize(ancestor) {
            Ok(base) => {
                let suffix = path.strip_prefix(ancestor).map_err(io::Error::other)?;
                return AbsolutePathBuf::from_absolute_path(base.join(suffix));
            }
            Err(err) => {
                ancestor = missing_prefix(ancestor, &err)
                    .and_then(Path::parent)
                    .ok_or(err)?
            }
        }
    }
}
