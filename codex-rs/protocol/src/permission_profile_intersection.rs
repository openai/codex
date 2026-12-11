use std::collections::BTreeSet;
use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_preserving_symlinks;
use codex_utils_path_uri::PathUri;
use thiserror::Error;

use crate::models::PermissionProfile;
use crate::permissions::FileSystemAccessMode;
use crate::permissions::FileSystemPath;
use crate::permissions::FileSystemPolicyProjection;
use crate::permissions::FileSystemSandboxEntry;
use crate::permissions::FileSystemSandboxKind;
use crate::permissions::FileSystemSandboxPolicy;
use crate::permissions::FileSystemSpecialPath;
use crate::permissions::NetworkSandboxPolicy;
use crate::permissions::PROTECTED_METADATA_PATH_NAMES;
use crate::permissions::ReadDenyMatcher;
use crate::permissions::default_read_only_subpaths_for_writable_root;
use crate::permissions::is_protected_metadata_name;
use crate::permissions::project_roots_glob_pattern;

const METADATA_LINKS: bool = cfg!(any(target_os = "linux", target_os = "macos"));

/// A policy cannot be intersected without weakening either input.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum PermissionIntersectionError {
    #[error("externally enforced filesystem permissions cannot be intersected safely")]
    ExternalSandbox,
    #[error("platform-default filesystem permissions cannot be intersected safely")]
    PlatformDefaults,
    #[error("unsupported permission path: {0}")]
    UnsupportedPath(String),
}

/// Intersects already-effective filesystem permissions and network access.
///
/// Both profiles must already be materialized for the same local executor and
/// cwd. macOS keeps mutable write paths intact for Seatbelt validation.
/// Unsupported policy shapes fail closed.
pub fn intersect_effective_permission_profiles(
    authority: &PermissionProfile,
    requested: &PermissionProfile,
    cwd: &Path,
) -> Result<PermissionProfile, PermissionIntersectionError> {
    if matches!(authority, PermissionProfile::External { .. })
        || matches!(requested, PermissionProfile::External { .. })
    {
        return Err(PermissionIntersectionError::ExternalSandbox);
    }
    AbsolutePathBuf::from_absolute_path_checked(cwd)
        .map_err(|error| PermissionIntersectionError::UnsupportedPath(error.to_string()))?;
    for profile in [authority, requested] {
        for entry in profile.file_system_sandbox_policy().entries {
            match entry.path {
                FileSystemPath::Path { path } => {
                    path.to_abs_path().map_err(|error| {
                        PermissionIntersectionError::UnsupportedPath(error.to_string())
                    })?;
                }
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::ProjectRoots { .. },
                } => {
                    return Err(PermissionIntersectionError::UnsupportedPath(
                        "workspace permissions must already be materialized".to_string(),
                    ));
                }
                FileSystemPath::GlobPattern { pattern }
                    if pattern.starts_with(&project_roots_glob_pattern(Path::new(""))) =>
                {
                    return Err(PermissionIntersectionError::UnsupportedPath(pattern));
                }
                FileSystemPath::GlobPattern { .. } | FileSystemPath::Special { .. } => {}
            }
        }
    }

    let mut authority_policy = authority.file_system_sandbox_policy();
    let mut requested_policy = requested.file_system_sandbox_policy();
    let root_path = FileSystemPath::Special {
        value: FileSystemSpecialPath::Root,
    };
    let network = if authority.network_sandbox_policy().is_enabled()
        && requested.network_sandbox_policy().is_enabled()
    {
        NetworkSandboxPolicy::Enabled
    } else {
        NetworkSandboxPolicy::Restricted
    };
    if matches!(authority, PermissionProfile::Disabled)
        && matches!(requested, PermissionProfile::Disabled)
    {
        return Ok(PermissionProfile::Disabled);
    }
    if authority_policy == requested_policy {
        return Ok(PermissionProfile::from_runtime_permissions(
            &authority_policy,
            network,
        ));
    }
    if matches!(authority_policy.kind, FileSystemSandboxKind::Unrestricted) {
        return Ok(PermissionProfile::from_runtime_permissions(
            &requested_policy,
            network,
        ));
    }
    if matches!(requested_policy.kind, FileSystemSandboxKind::Unrestricted) {
        return Ok(PermissionProfile::from_runtime_permissions(
            &authority_policy,
            network,
        ));
    }

    // Intersect common defaults but keep either side's no-write restrictions.
    let value = FileSystemSpecialPath::Minimal;
    let minimal = FileSystemSandboxEntry::new(
        FileSystemPath::Special { value },
        FileSystemAccessMode::Read,
    );
    let shared_defaults =
        authority_policy.entries.contains(&minimal) && requested_policy.entries.contains(&minimal);
    let mut boundaries = BTreeSet::new();
    for policy in [&mut authority_policy, &mut requested_policy] {
        policy.entries.retain(|e| {
            if let Some(source) = e.inherited_metadata_source() {
                boundaries.insert(source.clone());
                return false;
            }
            !shared_defaults || e != &minimal
        });
    }
    normalize_policy(&mut authority_policy)?;
    normalize_policy(&mut requested_policy)?;
    let tmpdir = FileSystemPath::Special {
        value: FileSystemSpecialPath::Tmpdir,
    };
    let temp_entries = [&authority_policy, &requested_policy].map(|policy| {
        policy
            .entries
            .iter()
            .filter(|entry| entry.path == tmpdir)
            .collect::<Vec<_>>()
    });
    let common_temp = match (temp_entries[0].as_slice(), temp_entries[1].as_slice()) {
        ([left], [right])
            if [left, right]
                .into_iter()
                .all(|entry| entry.access.can_write() && !entry.skips_missing_path()) =>
        {
            Some(FileSystemSandboxEntry::new(tmpdir.clone(), left.access))
        }
        ([], []) => None,
        ([entry], []) | ([], [entry])
            if entry.access.can_write() && !entry.skips_missing_path() =>
        {
            None
        }
        _ => {
            return Err(PermissionIntersectionError::UnsupportedPath(
                ":tmpdir restrictions require executor-local bindings".to_string(),
            ));
        }
    };
    for policy in [&mut authority_policy, &mut requested_policy] {
        policy.entries.retain(|entry| entry.path != tmpdir);
    }

    let authority_denies = ReadDenyMatcher::try_new_for_local_paths(&authority_policy, cwd)
        .map_err(PermissionIntersectionError::UnsupportedPath)?;
    let requested_denies = ReadDenyMatcher::try_new_for_local_paths(&requested_policy, cwd)
        .map_err(PermissionIntersectionError::UnsupportedPath)?;
    let slash_tmp = FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::SlashTmp,
        },
        FileSystemAccessMode::Write,
    );
    let shared_tmp = [&authority_policy, &requested_policy].map(|p| p.entries.contains(&slash_tmp));
    let tmp_root = if cfg!(unix) && shared_tmp.contains(&true) {
        Some(slash_tmp_root()?)
    } else {
        None
    };
    let literal_tmp = tmp_root.as_ref().map(|path| {
        FileSystemSandboxEntry::new(
            PathUri::from_abs_path(path).into(),
            FileSystemAccessMode::Write,
        )
    });
    let mut explicit_tmp = false;
    let unrestricted_reads = authority_policy.has_full_disk_read_access()
        && requested_policy.has_full_disk_read_access();
    let mut paths = Vec::new();
    let mut denies = Vec::new();
    let mut glob_depth: Option<Option<usize>> = None;
    let mut legacy_grants = Vec::new();
    let mut metadata_sources = BTreeSet::new();
    for policy in [&mut authority_policy, &mut requested_policy] {
        // Older optional reads can be either grants or exclusions. Only that
        // compatibility path needs a projected policy before launch on Unix.
        let is_optional = FileSystemSandboxEntry::skips_missing_path;
        let legacy = (!METADATA_LINKS || policy.entries.iter().any(is_optional))
            .then(|| policy.resolve_for_enforcement(cwd, FileSystemPolicyProjection::Native))
            .transpose()
            .map_err(|e| PermissionIntersectionError::UnsupportedPath(e.to_string()))?;
        let writable_roots = legacy
            .as_ref()
            .map(|plan| plan.writable_roots.as_slice())
            .unwrap_or_default();
        let full_read = policy.has_full_disk_read_access();
        // Record the physical root before collecting protected names. They also
        // tell host helper lookup which paths were writable before resume.
        if let Some(tmp) = &literal_tmp {
            explicit_tmp |= policy.entries.contains(tmp);
            bind_slash_tmp(policy, &slash_tmp.path, &tmp.path);
        }
        for entry in &policy.entries {
            if entry.access == FileSystemAccessMode::Deny && !denies.contains(entry) {
                denies.push(entry.clone());
            }
            if matches!(entry.path, FileSystemPath::GlobPattern { .. }) {
                glob_depth = Some(match glob_depth {
                    None => policy.glob_scan_max_depth,
                    Some(Some(previous)) => {
                        policy.glob_scan_max_depth.map(|depth| previous.max(depth))
                    }
                    Some(None) => None,
                });
            }
            let Some(path) = entry_path(entry, cwd)? else {
                continue;
            };
            if METADATA_LINKS && entry.access.can_write() && path.parent().is_some() {
                for name in PROTECTED_METADATA_PATH_NAMES {
                    let source = path.join(*name);
                    if !policy.can_write_local_path_with_cwd(&source, cwd) {
                        metadata_sources.insert(source.clone());
                        paths.push(source);
                    }
                }
            }
            // A previous resume can leave a metadata read without its original project.
            let read = METADATA_LINKS && entry.access == FileSystemAccessMode::Read;
            let metadata = read && is_metadata_name(&path);
            let source = metadata
                && (path.is_symlink()
                    || entry.skips_missing_path()
                        && path
                            .parent()
                            .is_some_and(|p| policy.can_read_local_path_with_cwd(&p, cwd)));
            let inherited = source || metadata && full_read || read && unrestricted_reads;
            if source {
                metadata_sources.insert(path.clone());
            }
            // A normalized Linux target may be the child's only read grant.
            if entry.skips_missing_path()
                && !inherited
                && !(cfg!(target_os = "linux")
                    && read
                    && path.exists()
                    && matches!(entry.path, FileSystemPath::Path { .. }))
                && (entry.access != FileSystemAccessMode::Read
                    || !writable_roots.iter().any(|root| {
                        root.read_only_subpaths.contains(&path)
                            || default_read_only_subpaths_for_writable_root(
                                &root.root, /*protect_missing_dot_codex*/ false,
                            )
                            .contains(&path)
                            || path.parent().as_ref() == Some(&root.root) && is_metadata_name(&path)
                    }))
            {
                return Err(PermissionIntersectionError::UnsupportedPath(
                    "non-metadata optional permissions".to_string(),
                ));
            }
            paths.push(path);
        }
        if !METADATA_LINKS && let Some(resolved) = legacy {
            paths.extend(resolved.readable_roots);
            for root in &resolved.writable_roots {
                paths.push(root.root.clone());
                paths.extend(
                    PROTECTED_METADATA_PATH_NAMES
                        .iter()
                        .map(|name| root.root.join(name)),
                );
                paths.extend(root.read_only_subpaths.iter().cloned());
            }
            legacy_grants.push(resolved.writable_roots);
        }
    }
    let sources = [
        (&authority_policy, authority_denies.as_ref()),
        (&requested_policy, requested_denies.as_ref()),
    ];
    paths.sort_by(|left, right| {
        left.as_path()
            .components()
            .count()
            .cmp(&right.as_path().components().count())
            .then_with(|| left.as_path().cmp(right.as_path()))
    });
    paths.dedup();
    denies.sort_by_cached_key(|entry| format!("{:?}", entry.path));
    let mut intersection = FileSystemSandboxPolicy::restricted(denies);
    intersection.glob_scan_max_depth = glob_depth.flatten();
    let intersection_denies = ReadDenyMatcher::try_new_for_local_paths(&intersection, cwd)
        .map_err(PermissionIntersectionError::UnsupportedPath)?;

    let mut retained_writes = BTreeSet::new();
    for path in paths {
        let [left, right] =
            sources.map(|(policy, denies)| effective_access(policy, denies, path.as_path(), cwd));
        let mut access = intersect_access(left, right);
        // Dropping a source keeps its target restricted unless independently reopened.
        let inherited_read = access.can_write()
            && legacy_grants.iter().any(|roots| {
                let mut covering = roots
                    .iter()
                    .filter(|r| path.starts_with(&r.root))
                    .peekable();
                covering.peek().is_some()
                    && covering.all(|r| r.read_only_subpaths.iter().any(|p| path.starts_with(p)))
            });
        if inherited_read {
            access = FileSystemAccessMode::Read;
        }
        let current = effective_access(
            &intersection,
            intersection_denies.as_ref(),
            path.as_path(),
            cwd,
        );
        let optional_metadata = sources.into_iter().any(|(policy, _)| {
            policy.entries.iter().any(|entry| {
                entry.skips_missing_path()
                    && entry_path(entry, cwd).ok().flatten().as_ref() == Some(&path)
            })
        });
        let required_restriction = sources.into_iter().any(|(policy, _)| {
            policy.entries.iter().any(|entry| {
                !entry.skips_missing_path()
                    && !entry.access.can_write()
                    && entry_path(entry, cwd).ok().flatten().as_ref() == Some(&path)
            })
        });
        // The launch host rechecks exclusions without adding read grants.
        if metadata_sources.contains(&path) {
            if !path.parent().is_some_and(|p| retained_writes.contains(&p)) {
                boundaries.insert(path.clone());
            }
            if !required_restriction && current.can_read() && access == FileSystemAccessMode::Read {
                continue;
            }
            // Bubblewrap follows the source of an explicit read bind. The link name
            // alone cannot authorize exposing its target to the resumed child.
            if cfg!(target_os = "linux")
                && access == FileSystemAccessMode::Read
                && !unrestricted_reads
                && path.is_symlink()
            {
                let target = path
                    .canonicalize()
                    .map_err(|e| PermissionIntersectionError::UnsupportedPath(e.to_string()))?;
                if sources.iter().any(|(policy, denies)| {
                    !effective_access(policy, *denies, &target, cwd).can_read()
                }) {
                    return Err(PermissionIntersectionError::UnsupportedPath(format!(
                        "metadata link escapes readable roots: {}",
                        path.display()
                    )));
                }
            }
        }
        // A shared temp root still owns metadata even under a broader write.
        let keep_tmp =
            shared_tmp == [true, true] && access.can_write() && tmp_root.as_ref() == Some(&path);
        if access == current
            && !keep_tmp
            && !required_restriction
            && (!optional_metadata
                || access == FileSystemAccessMode::Deny
                || METADATA_LINKS && common_temp.is_none())
        {
            continue;
        }
        // A redundant temp grant cannot protect metadata through the broader
        // grant. Keep the inherited boundary, including for host helper lookup.
        if access.can_write() && access != current {
            retained_writes.insert(path.clone());
        }
        let path = if path.as_path().parent().is_none()
            && cwd.starts_with(path.as_path())
            && sources
                .into_iter()
                .all(|(policy, _)| policy.entries.iter().any(|entry| entry.path == root_path))
        {
            root_path.clone()
        } else {
            path.into()
        };
        let optional_metadata = optional_metadata || inherited_read;
        let entry =
            if optional_metadata && !required_restriction && access == FileSystemAccessMode::Read {
                FileSystemSandboxEntry::skip_missing_path(path, access)
            } else {
                FileSystemSandboxEntry::new(path, access)
            };
        if !intersection.entries.contains(&entry) {
            intersection.entries.push(entry);
        }
    }
    // Rebinding an indirect /tmp on a later launch would move the write
    // without moving its read-only descendants. Keep that grant physical.
    if shared_tmp == [true, true]
        && let Some(tmp) = literal_tmp
        && tmp_root.is_some_and(|root| {
            root.as_path() == Path::new("/tmp")
                || cfg!(target_os = "macos") && root.as_path() == Path::new("/private/tmp")
        })
        && let Some(index) = intersection.entries.iter().position(|entry| entry == &tmp)
    {
        if explicit_tmp {
            intersection.entries.push(slash_tmp);
        } else {
            intersection.entries[index] = slash_tmp;
        }
    }
    if shared_defaults {
        intersection.entries.push(minimal);
    }
    if let Some(temp) = common_temp {
        intersection.entries.push(temp);
    }
    // The launch host may still grant scratch writes after the last explicit write is gone.
    for source in boundaries {
        let value = FileSystemSpecialPath::InheritedMetadata { source };
        intersection.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::Special { value },
            FileSystemAccessMode::Deny,
        ));
    }
    Ok(PermissionProfile::from_runtime_permissions(
        &intersection,
        network,
    ))
}

fn bind_slash_tmp(
    policy: &mut FileSystemSandboxPolicy,
    symbolic: &FileSystemPath,
    literal: &FileSystemPath,
) {
    for entry in &mut policy.entries {
        if &entry.path == symbolic {
            entry.path = literal.clone();
        }
    }
}

fn is_metadata_name(path: &AbsolutePathBuf) -> bool {
    path.file_name().is_some_and(is_protected_metadata_name)
}

fn normalize_policy(
    policy: &mut FileSystemSandboxPolicy,
) -> Result<(), PermissionIntersectionError> {
    if policy.include_platform_defaults() {
        return Err(PermissionIntersectionError::PlatformDefaults);
    }
    for entry in &mut policy.entries {
        match &entry.path {
            FileSystemPath::Path { path } => {
                let path = path.to_abs_path().map_err(|error| {
                    PermissionIntersectionError::UnsupportedPath(error.to_string())
                })?;
                // Seatbelt validates mutable write aliases on the execution host.
                if cfg!(target_os = "macos") && entry.access.can_write() {
                    entry.path = path
                        .normalize_system_aliases()
                        .map_err(|e| PermissionIntersectionError::UnsupportedPath(e.to_string()))?
                        .into();
                    continue;
                }
                // Keep metadata symlinks literal for launch. Reject mutable aliases in their parent.
                if entry.access == FileSystemAccessMode::Read
                    && METADATA_LINKS
                    && is_metadata_name(&path)
                    && path.is_symlink()
                    && let Some(parent) = path.parent()
                    && let Ok(physical) = parent.canonicalize()
                    && canonicalize_preserving_symlinks(parent.as_path())
                        .ok()
                        .as_deref()
                        == Some(physical.as_path())
                    && let Some(name) = path.file_name()
                {
                    entry.path = physical.join(name).into();
                    continue;
                }
                let physical = if entry.access.can_write()
                    || entry.access == FileSystemAccessMode::Read
                        && !entry.skips_missing_path()
                        && !matches!(path.try_exists(), Ok(false))
                {
                    path.canonicalize().map_err(|error| {
                        PermissionIntersectionError::UnsupportedPath(format!(
                            "{}: {error}",
                            path.as_path().display()
                        ))
                    })?
                } else {
                    physical_path(&path)?
                };
                let logical = path.ancestors().find_map(|ancestor| {
                    std::fs::symlink_metadata(ancestor.as_path()).ok()?;
                    let preserved = canonicalize_preserving_symlinks(ancestor.as_path()).ok()?;
                    let suffix = path.as_path().strip_prefix(ancestor.as_path()).ok()?;
                    Some(
                        AbsolutePathBuf::from_absolute_path_checked(preserved)
                            .ok()?
                            .join_literal(suffix),
                    )
                });
                if !entry.access.can_write() && logical.as_ref() != Some(&physical) {
                    return Err(PermissionIntersectionError::UnsupportedPath(format!(
                        "symlinked restriction: {}",
                        path.as_path().display()
                    )));
                }
                entry.path = physical.into();
            }
            FileSystemPath::GlobPattern { pattern }
                if entry.access != FileSystemAccessMode::Deny || entry.skips_missing_path() =>
            {
                return Err(PermissionIntersectionError::UnsupportedPath(format!(
                    "glob permissions: {pattern}"
                )));
            }
            FileSystemPath::GlobPattern { .. } => {}
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Root | FileSystemSpecialPath::Tmpdir,
            } => {}
            FileSystemPath::Special {
                value: FileSystemSpecialPath::SlashTmp,
            } => {
                if cfg!(unix) && !entry.access.can_write() {
                    entry.path = slash_tmp_root()?.into();
                }
            }
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Minimal,
            } => return Err(PermissionIntersectionError::PlatformDefaults),
            FileSystemPath::Special { value } => {
                return Err(PermissionIntersectionError::UnsupportedPath(format!(
                    "{value:?}"
                )));
            }
        }
    }
    Ok(())
}

fn entry_path(
    entry: &FileSystemSandboxEntry,
    cwd: &Path,
) -> Result<Option<AbsolutePathBuf>, PermissionIntersectionError> {
    match &entry.path {
        FileSystemPath::Path { path } => path
            .to_abs_path()
            .map(Some)
            .map_err(|error| PermissionIntersectionError::UnsupportedPath(error.to_string())),
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        } => cwd
            .ancestors()
            .last()
            .and_then(|root| AbsolutePathBuf::from_absolute_path_checked(root).ok())
            .map(Some)
            .ok_or_else(|| PermissionIntersectionError::UnsupportedPath(cwd.display().to_string())),
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Tmpdir | FileSystemSpecialPath::SlashTmp,
        } => Ok(None),
        FileSystemPath::Special { value } => Err(PermissionIntersectionError::UnsupportedPath(
            format!("{value:?}"),
        )),
        FileSystemPath::GlobPattern { .. } => Ok(None),
    }
}

// Bind grants and restrictions alike, even when /tmp is absent during resume.
fn slash_tmp_root() -> Result<AbsolutePathBuf, PermissionIntersectionError> {
    let tmp = AbsolutePathBuf::from_absolute_path_checked("/tmp")
        .map_err(|error| PermissionIntersectionError::UnsupportedPath(error.to_string()))?;
    physical_path(&tmp)
}

fn physical_path(path: &AbsolutePathBuf) -> Result<AbsolutePathBuf, PermissionIntersectionError> {
    for ancestor in path.ancestors() {
        if let Ok(physical) = ancestor.canonicalize()
            && let Ok(suffix) = path.as_path().strip_prefix(ancestor.as_path())
        {
            return Ok(physical.join_literal(suffix));
        }
    }
    Err(PermissionIntersectionError::UnsupportedPath(
        path.as_path().display().to_string(),
    ))
}

fn effective_access(
    policy: &FileSystemSandboxPolicy,
    denies: Option<&ReadDenyMatcher>,
    path: &Path,
    cwd: &Path,
) -> FileSystemAccessMode {
    if denies.is_some_and(|matcher| matcher.is_local_path_read_denied(path)) {
        FileSystemAccessMode::Deny
    } else if policy.can_write_local_path_with_cwd(path, cwd) {
        FileSystemAccessMode::Write
    } else if policy.can_read_local_path_with_cwd(path, cwd) {
        FileSystemAccessMode::Read
    } else {
        FileSystemAccessMode::Deny
    }
}

fn intersect_access(
    left: FileSystemAccessMode,
    right: FileSystemAccessMode,
) -> FileSystemAccessMode {
    match (left, right) {
        (FileSystemAccessMode::Deny, _) | (_, FileSystemAccessMode::Deny) => {
            FileSystemAccessMode::Deny
        }
        (FileSystemAccessMode::Write, FileSystemAccessMode::Write) => FileSystemAccessMode::Write,
        (FileSystemAccessMode::Read | FileSystemAccessMode::Write, _) => FileSystemAccessMode::Read,
    }
}

#[cfg(test)]
#[path = "permission_profile_intersection_tests.rs"]
mod tests;
