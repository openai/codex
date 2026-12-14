use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::PermissionIntersectionError;
use super::intersect_effective_permission_profiles;
use crate::models::PermissionProfile;
use crate::permissions::FileSystemAccessMode;
use crate::permissions::FileSystemAccessMode::Deny;
use crate::permissions::FileSystemAccessMode::Read;
use crate::permissions::FileSystemAccessMode::Write;
use crate::permissions::FileSystemPath;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::permissions::FileSystemPolicyProjection;
use crate::permissions::FileSystemSandboxEntry;
use crate::permissions::FileSystemSandboxPolicy;
use crate::permissions::FileSystemSandboxPolicyContext;
use crate::permissions::FileSystemSpecialPath;
use crate::permissions::FileSystemSpecialPath::Minimal;
use crate::permissions::FileSystemSpecialPath::Tmpdir;
use crate::permissions::NetworkSandboxPolicy;
use crate::permissions::NetworkSandboxPolicy::Enabled;
use crate::permissions::NetworkSandboxPolicy::Restricted;
use crate::permissions::ReadDenyMatcher;
use crate::permissions::project_roots_glob_pattern;

fn absolute(path: &Path) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(path).expect("absolute test path")
}

fn canonical(temp: &TempDir) -> AbsolutePathBuf {
    absolute(temp.path())
        .canonicalize()
        .expect("canonical root")
}

fn managed(entries: Vec<FileSystemSandboxEntry>) -> PermissionProfile {
    PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(entries),
        Restricted,
    )
}

fn entry(path: &Path, access: FileSystemAccessMode) -> FileSystemSandboxEntry {
    FileSystemSandboxEntry::new(absolute(path).into(), access)
}

fn special(value: FileSystemSpecialPath, access: FileSystemAccessMode) -> FileSystemSandboxEntry {
    FileSystemSandboxEntry::new(FileSystemPath::Special { value }, access)
}

fn skipped(path: FileSystemPath, access: FileSystemAccessMode) -> FileSystemSandboxEntry {
    FileSystemSandboxEntry::skip_missing_path(path, access)
}

fn deny_glob(pattern: &str) -> FileSystemSandboxEntry {
    FileSystemSandboxEntry::new(
        FileSystemPath::GlobPattern {
            pattern: pattern.into(),
        },
        Deny,
    )
}

fn root_read() -> FileSystemSandboxEntry {
    FileSystemSandboxPolicy::read_only().entries[0].clone()
}

fn rooted(
    root: &AbsolutePathBuf,
    access: FileSystemAccessMode,
    entries: impl IntoIterator<Item = FileSystemSandboxEntry>,
) -> PermissionProfile {
    let mut all_entries = vec![root_read(), entry(root.as_path(), access)];
    all_entries.extend(entries);
    managed(all_entries)
}

fn workspace(root: &AbsolutePathBuf, network: NetworkSandboxPolicy) -> PermissionProfile {
    PermissionProfile::workspace_write_with(
        &[],
        network,
        /*exclude_tmpdir_env_var*/ false,
        /*exclude_slash_tmp*/ true,
    )
    .materialize_project_roots_with_workspace_roots(std::slice::from_ref(root))
}

fn intersection(
    left: &PermissionProfile,
    right: &PermissionProfile,
    cwd: &AbsolutePathBuf,
) -> PermissionProfile {
    intersect_effective_permission_profiles(left, right, cwd.as_path()).expect("safe intersection")
}

#[test]
fn effective_workspace_intersection_preserves_network_metadata_and_temp() {
    let temp = TempDir::new().expect("workspace");
    let root = canonical(&temp);
    let project = root.join("project");
    std::fs::create_dir(project.as_path()).expect("project directory");
    let gitdir = root.join("external-gitdir");
    std::fs::create_dir(gitdir.as_path()).expect("worktree gitdir");
    std::fs::write(
        project.join(".git").as_path(),
        format!("gitdir: {}", gitdir.as_path().display()),
    )
    .expect("worktree git pointer");
    let authority = workspace(&root, Enabled);
    let mut requested_policy = workspace(&project, Restricted).file_system_sandbox_policy();
    requested_policy
        .entries
        .push(skipped(gitdir.clone().into(), Read));
    let requested = PermissionProfile::from_runtime_permissions(&requested_policy, Restricted);
    let result = intersection(&authority, &requested, &project);
    let policy = result.file_system_sandbox_policy();

    // Keep :tmpdir independent of the workspace fixtures, which themselves live
    // under the host's temporary directory.
    let scratch = TempDir::new().expect("temporary directory grant");
    let scratch_root = canonical(&scratch);
    let cwd = PathUri::from_abs_path(&root);
    let temporary_directories = [PathUri::from_abs_path(&scratch_root)];
    let context = FileSystemSandboxPolicyContext {
        cwd: &cwd,
        workspace_roots: std::slice::from_ref(&cwd),
        user_home_dir: None,
        temporary_directories: Some(&temporary_directories),
    };
    assert_eq!(
        [&root, &project, &scratch_root]
            .map(|path| policy.resolve_access(&PathUri::from_abs_path(path), &context)),
        [Read, Write, Write]
    );
    assert_eq!(result.network_sandbox_policy(), Restricted);
    assert!(policy.entries.contains(&special(Tmpdir, Write)));
    for name in [".git", ".agents", ".codex", ".aws"] {
        let protected = project.join(name);
        assert!(!policy.can_write_local_path_with_cwd(protected.as_path(), root.as_path()));
        assert!(policy.can_read_local_path_with_cwd(&protected, &root));
    }
    assert!(policy.entries.contains(&skipped(gitdir.into(), Read)));
    let strict = rooted(
        &project,
        Write,
        [entry(project.join(".git").as_path(), Read)],
    );
    let strict = intersection(&requested, &strict, &project).file_system_sandbox_policy();
    let git_protection = entry(project.join(".git").as_path(), Read);
    assert!(strict.entries.contains(&git_protection));
}

#[test]
fn exact_denies_nested_read_carveouts_and_reopened_writes_are_preserved() {
    let temp = TempDir::new().expect("workspace");
    let root = canonical(&temp);
    let shared = root.join("shared");
    let editable = shared.join("editable");
    let left_secret = root.join("left-secret.env");
    let right_secret = root.join("right-secret.token");
    for directory in [&editable, &left_secret, &right_secret] {
        std::fs::create_dir_all(directory.as_path()).expect("policy directory");
    }
    let left = rooted(
        &root,
        Write,
        [
            entry(shared.as_path(), Read),
            entry(editable.as_path(), Write),
            entry(left_secret.as_path(), Deny),
            deny_glob("**/*.env"),
        ],
    );
    let mut left_policy = left.file_system_sandbox_policy();
    left_policy.glob_scan_max_depth = Some(2);
    let left = PermissionProfile::from_runtime_permissions(&left_policy, Restricted);
    let right = rooted(
        &root,
        Write,
        [
            entry(shared.as_path(), Write),
            entry(editable.as_path(), Write),
            entry(right_secret.as_path(), Deny),
            deny_glob("**/*.token"),
        ],
    );
    let mut right_policy = right.file_system_sandbox_policy();
    right_policy.glob_scan_max_depth = Some(4);
    let right = PermissionProfile::from_runtime_permissions(&right_policy, Restricted);
    let result = intersection(&left, &right, &root);
    let policy = result.file_system_sandbox_policy();
    let denies = ReadDenyMatcher::try_new_for_local_paths(&policy, root.as_path())
        .expect("valid merged deny globs")
        .expect("merged denies");
    assert_eq!(
        [&root, &shared, &editable]
            .map(|path| policy
                .resolve_access_for_local_path_with_cwd(path.as_path(), root.as_path())),
        [Write, Read, Write]
    );
    assert_eq!(
        [
            &left_secret,
            &right_secret,
            &root.join("credentials.env"),
            &root.join("credentials.token"),
        ]
        .map(|path| denies.is_local_path_read_denied(path.as_path())),
        [true, true, true, true]
    );
    assert_eq!(policy.glob_scan_max_depth, Some(4));
    assert!(policy.entries.contains(&entry(left_secret.as_path(), Deny)));
    assert_eq!(result, intersection(&right, &left, &root));
    let unbounded = rooted(&root, Write, [deny_glob("**/*.key")]);
    assert_eq!(
        intersection(&left, &unbounded, &root)
            .file_system_sandbox_policy()
            .glob_scan_max_depth,
        None
    );
}

#[test]
fn temporary_directory_restrictions_fail_closed() {
    let temp = TempDir::new().expect("workspace");
    let root = canonical(&temp);
    let writable = workspace(&root, Restricted);
    for access in [Read, Deny] {
        let restricted = rooted(&root, Write, [special(Tmpdir, access)]);
        assert!(matches!(
            intersect_effective_permission_profiles(&restricted, &writable, root.as_path()),
            Err(PermissionIntersectionError::UnsupportedPath(_))
        ));
    }
}

#[test]
fn identical_unrestricted_and_disabled_profiles_keep_existing_enforcement() {
    let temp = TempDir::new().expect("workspace");
    let root = absolute(temp.path());
    let readonly = PermissionProfile::read_only();
    let disabled = PermissionProfile::Disabled;
    assert_eq!(intersection(&disabled, &readonly, &root), readonly);
    assert_eq!(intersection(&readonly, &disabled, &root), readonly);
    assert_eq!(intersection(&disabled, &disabled, &root), disabled);
    let unrestricted = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::unrestricted(),
        Enabled,
    );
    assert_eq!(intersection(&unrestricted, &readonly, &root), readonly);

    let minimal = managed(vec![special(Minimal, Read)]);
    assert_eq!(intersection(&minimal, &minimal, &root), minimal);
    let filesystem_root = root.as_path().ancestors().last().unwrap();
    let explicit = managed(vec![entry(filesystem_root, Read)]);
    assert!(
        !intersection(&explicit, &explicit, &root)
            .file_system_sandbox_policy()
            .has_full_disk_read_access()
    );
}

#[test]
fn unsupported_unresolved_and_optional_policy_shapes_fail_closed() {
    let temp = TempDir::new().expect("workspace");
    let root = canonical(&temp);
    let readonly = PermissionProfile::read_only();
    let external = PermissionProfile::External { network: Enabled };
    for (left, right) in [(&external, &readonly), (&readonly, &external)] {
        assert_eq!(
            intersect_effective_permission_profiles(left, right, root.as_path()),
            Err(PermissionIntersectionError::ExternalSandbox)
        );
    }
    let unmaterialized = PermissionProfile::workspace_write();
    assert!(matches!(
        intersect_effective_permission_profiles(&unmaterialized, &readonly, root.as_path()),
        Err(PermissionIntersectionError::UnsupportedPath(_))
    ));
    let minimal = managed(vec![special(Minimal, Read)]);
    assert_eq!(
        intersect_effective_permission_profiles(&minimal, &readonly, root.as_path()),
        Err(PermissionIntersectionError::PlatformDefaults)
    );

    let optional_write = rooted(&root, Write, [skipped(root.clone().into(), Write)]);
    let invalid_glob = rooted(&root, Write, [deny_glob("**/[z-a]")]);
    let optional_glob = rooted(&root, Write, [skipped(deny_glob("**/*.env").path, Deny)]);
    let unresolved_pattern = project_roots_glob_pattern(Path::new("**/*.env"));
    let unresolved_glob = rooted(&root, Write, [deny_glob(&unresolved_pattern)]);
    let duplicate_tmpdir = managed(vec![
        root_read(),
        special(Tmpdir, Read),
        skipped(FileSystemPath::Special { value: Tmpdir }, Write),
    ]);
    for unsupported in [
        &optional_write,
        &invalid_glob,
        &optional_glob,
        &unresolved_glob,
        &duplicate_tmpdir,
    ] {
        assert!(matches!(
            intersect_effective_permission_profiles(unsupported, &readonly, root.as_path()),
            Err(PermissionIntersectionError::UnsupportedPath(_))
        ));
    }
    assert!(matches!(
        intersect_effective_permission_profiles(
            &readonly,
            &readonly,
            Path::new("relative/workspace")
        ),
        Err(PermissionIntersectionError::UnsupportedPath(_))
    ));
}

#[cfg(unix)]
#[test]
fn canonical_grants_cannot_escape_through_readable_or_writable_symlinks() {
    let temp = TempDir::new().expect("workspace");
    let root = canonical(&temp);
    let outside_temp = TempDir::new().expect("outside workspace");
    let outside = canonical(&outside_temp);
    let escaped = root.join("escaped");
    let inside = root.join("inside");
    let internal_alias = root.join("internal-alias");
    std::fs::create_dir(inside.as_path()).expect("inside directory");
    std::os::unix::fs::symlink(outside.as_path(), escaped.as_path()).expect("outside symlink");
    std::os::unix::fs::symlink(inside.as_path(), internal_alias.as_path()).expect("inside symlink");

    let parent = rooted(&root, Write, []);
    let child = rooted(&escaped, Write, []);
    let policy = intersection(&parent, &child, &root).file_system_sandbox_policy();
    assert!(!policy.can_write_local_path_with_cwd(outside.as_path(), root.as_path()));

    let parent = managed(vec![entry(root.as_path(), Read)]);
    let child = managed(vec![entry(escaped.as_path(), Read)]);
    assert!(matches!(
        intersect_effective_permission_profiles(&parent, &child, root.as_path()),
        Err(PermissionIntersectionError::UnsupportedPath(_))
    ));

    let parent = rooted(&root, Write, []);
    let child = rooted(&internal_alias, Write, []);
    let policy = intersection(&parent, &child, &root).file_system_sandbox_policy();
    if cfg!(target_os = "macos") {
        assert!(!policy.can_write_local_path_with_cwd(&inside, &root));
        assert!(policy.entries.contains(&entry(&internal_alias, Write)));
        return;
    }
    assert!(policy.can_write_local_path_with_cwd(inside.as_path(), root.as_path()));
    assert!(
        !policy
            .entries
            .contains(&entry(internal_alias.as_path(), Write))
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn resume_keeps_metadata_link_entries_without_sealing_siblings() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let root = canonical(&temp);
    let project = root.join("project");
    let shared = root.join("shared");
    let settings = shared.join("settings");
    let bridge = AbsolutePathBuf::from_absolute_path(shared.as_path().join("~")).unwrap();
    let pivot = shared.join("pivot");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir_all(&pivot).unwrap();
    let source = project.join(".codex");
    let parent = rooted(&project, Write, [entry(&shared, Write)]);
    let child = rooted(&shared, Write, []);

    // A direct dangling target needs a concrete restriction even if the source is dropped.
    symlink(&settings, &source).unwrap();
    let direct = intersection(&parent, &child, &project);
    let readonly = managed(vec![root_read()]);
    let reduced = intersection(&direct, &readonly, &project);
    assert!(reduced.has_inherited_metadata());
    assert_eq!(intersection(&reduced, &child, &project), reduced);
    let direct = intersection(&direct, &child, &project).file_system_sandbox_policy();
    assert!(!direct.can_write_local_path_with_cwd(&settings, &project));
    assert!(direct.can_write_local_path_with_cwd(&shared.join("sibling"), &project));

    // A replacement must not turn the inherited write exclusion into a read grant.
    let limited = managed(vec![entry(&shared, Write)]);
    let resumed = intersection(&parent, &limited, &project).file_system_sandbox_policy();
    symlink(&project, &settings).unwrap();
    let reads = resumed.get_readable_roots_with_cwd(&project);
    assert_eq!(reads, std::slice::from_ref(&shared));
    std::fs::remove_file(&settings).unwrap();

    // Both the intermediate symlink and the directory visited by `..` must stay
    // in place, without blocking unrelated writes beneath the latter.
    std::fs::remove_file(&source).unwrap();
    std::fs::create_dir(&settings).unwrap();
    symlink("pivot/../settings", &bridge).unwrap();
    symlink(&bridge, &source).unwrap();
    let bounded = intersection(&parent, &child, &project);
    let limited = managed(vec![entry(&root, Read), entry(&shared, Write)]);
    for profile in [
        &bounded,
        &intersection(&child, &bounded, &project),
        &intersection(&parent, &limited, &project),
    ] {
        let policy = profile.file_system_sandbox_policy();
        let resolved = policy
            .resolve_for_enforcement(&project, FileSystemPolicyProjection::Native)
            .unwrap();
        let grant = &resolved.writable_roots[0];
        assert_eq!(grant.root, shared);
        assert!(grant.protected_entries.contains(&bridge));
        assert!(grant.protected_entries.contains(&pivot));
        assert!(grant.read_only_subpaths.contains(&settings));
        let sibling = pivot.join("sibling");
        assert!(grant.is_path_writable(&sibling));
        assert!(policy.can_write_local_path_with_cwd(&sibling, &project));
        assert!(!policy.can_write_local_path_with_cwd(&project, &project));
    }

    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    symlink("local", other.join(".agents")).unwrap();
    let writes = [entry(&project, Write), entry(&shared, Write)];
    let owner = rooted(&other, Write, writes.clone());
    let saved = managed(writes.to_vec());
    let grants = |p| {
        intersection(p, &saved, &project)
            .file_system_sandbox_policy()
            .get_writable_roots_with_cwd_preserving_mutable_paths(&project)
    };
    assert_eq!(grants(&owner), grants(&parent));
    let reader = managed(vec![entry(&shared, Read)]);
    let narrow = intersection(&reader, &bounded, &project);
    assert_eq!(intersection(&reader, &narrow, &project), narrow);

    // A retained project's missing name must not grant new reads after it becomes a link.
    std::fs::remove_file(&source).unwrap();
    let write = entry(&project, Write);
    let local = managed(vec![write.clone()]);
    let with_metadata = managed(vec![write, skipped(source.clone().into(), Read)]);
    let read_only = intersection(&with_metadata, &readonly, &project);
    assert_eq!(read_only, intersection(&local, &readonly, &project));
    let kept = intersection(&with_metadata, &local, &project).file_system_sandbox_policy();
    symlink(&settings, &source).unwrap();
    let roots = kept.get_readable_roots_with_cwd(&project);
    assert_eq!(roots, std::slice::from_ref(&project));
    assert!(!kept.can_write_local_path_with_cwd(&source, &project));

    let agents = project.join(".agents");
    std::fs::create_dir(&agents).unwrap();
    let common = entry(&agents, Read);
    let reader = managed(vec![common.clone()]);
    let wider = managed(vec![common, entry(&shared, Read)]);
    for authority in [&readonly, &wider] {
        let policy = intersection(authority, &reader, &project).file_system_sandbox_policy();
        let roots = policy.get_readable_roots_with_cwd(&project);
        assert_eq!(roots, std::slice::from_ref(&agents));
    }

    #[cfg(target_os = "linux")]
    {
        let src = project.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::remove_dir(&agents).unwrap();
        symlink(&shared, &agents).unwrap();
        let base = special(Minimal, Read);
        let saved = managed(vec![base.clone(), entry(&src, Write), entry(&agents, Read)]);
        let owner = managed(vec![base, entry(&project, Write)]);
        assert!(matches!(
            intersect_effective_permission_profiles(&owner, &saved, &project),
            Err(PermissionIntersectionError::UnsupportedPath(_))
        ));
        std::fs::remove_file(&agents).unwrap();
        symlink(&src, &agents).unwrap();
        assert!(
            intersection(&owner, &saved, &project)
                .file_system_sandbox_policy()
                .can_read_local_path_with_cwd(&src, &project)
        );
    }

    let nested_child = rooted(&shared, Write, [entry(&pivot, Write)]);
    let bounded = intersection(&nested_child, &child, &project);
    let policy = intersection(&bounded, &child, &project).file_system_sandbox_policy();
    assert!(!policy.can_write_local_path_with_cwd(&pivot.join(".agents"), &project));
    assert!(policy.can_write_local_path_with_cwd(&pivot.join("sibling"), &project));

    // Dropping a nested project cannot add a new read outside either profile.
    let outside = TempDir::new().unwrap();
    std::fs::remove_file(&source).unwrap();
    let nested = managed(vec![entry(&root, Write), entry(&project, Write)]);
    let broad = managed(vec![entry(&root, Write)]);
    for target in [None, Some(outside.path())] {
        if let Some(target) = target {
            symlink(target, &source).unwrap();
        }
        let result = intersection(&nested, &broad, &root).file_system_sandbox_policy();
        assert!(!result.can_write_local_path_with_cwd(&source, &root));
        assert!(result.can_write_local_path_with_cwd(&project.join("ok"), &root));
        assert!(!result.can_read_local_path_with_cwd(outside.path(), &root));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn resume_protects_a_project_target_when_tmpdir_is_bound_at_launch() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let root = canonical(&temp);
    let project = root.join("project");
    let scratch = root.join("scratch");
    let target = scratch.join("settings");
    let current = scratch.join("current");
    let source = project.join(".codex");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    symlink("settings", &current).unwrap();

    let grant = special(Tmpdir, Write);
    let bind = |profile: &PermissionProfile, binding: &AbsolutePathBuf| {
        let mut policy = profile.file_system_sandbox_policy();
        let tmp = policy.entries.iter_mut().find(|e| **e == grant).unwrap();
        tmp.path = binding.clone().into();
        let (resolved, _) = policy
            .resolve_for_linux_mounts(&project, Some(binding))
            .unwrap();
        let grants = resolved.writable_roots;
        if binding == &root {
            return grants.into_iter().find(|r| &r.root == binding).unwrap();
        }
        if binding == &scratch {
            // Only scratch may be writable, even if the runner's TMPDIR covers the project.
            assert!(!resolved.has_full_disk_write_access);
            assert!(grants.iter().all(|grant| !grant.is_path_writable(&project)));
        }
        let root = grants.into_iter().find(|r| r.root == scratch).unwrap();
        assert!(root.read_only_subpaths.contains(&target));
        assert!(root.is_path_writable(&scratch.join("sibling")));
        root
    };

    let child = managed(vec![root_read(), grant.clone()]);
    let parent = rooted(&project, Write, [grant.clone()]);
    let temp_only = managed(vec![grant.clone()]);
    let policy = intersection(&parent, &temp_only, &project).file_system_sandbox_policy();
    let reads = policy.get_readable_roots_with_cwd(&project);
    assert!(!reads.contains(&project));
    let gitdir = root.join("admin");
    std::fs::create_dir(&gitdir).unwrap();
    let gitfile = project.join(".git");
    std::fs::write(&gitfile, "gitdir: ../admin").unwrap();
    let limited = managed(vec![
        root_read(),
        grant.clone(),
        entry(&root.join("secret"), Deny),
        entry(&project.join(".aws"), Deny),
    ]);
    for saved in [&child, &limited, &temp_only] {
        let reduced = intersection(&parent, saved, &project);
        let no_temp = intersection(&reduced, &managed(vec![root_read()]), &project);
        let policy = no_temp.file_system_sandbox_policy();
        assert!(!policy.can_write_local_path_with_cwd(&gitfile, &project));
        let ancestor = bind(&intersection(&reduced, saved, &project), &root);
        assert!(!ancestor.is_path_writable(&source));
        assert!(!ancestor.is_path_writable(&gitfile));
        if cfg!(target_os = "linux") {
            assert!(!ancestor.is_path_writable(&gitdir.join("config")));
        }
        assert!(ancestor.is_path_writable(&project.join("sibling")));
    }
    std::fs::remove_file(gitfile).unwrap();

    // The executor binds TMPDIR only after resume. Keep the dangling target on both resumes.
    symlink(&target, &source).unwrap();
    let bounded = intersection(&workspace(&project, Restricted), &child, &project);
    for profile in [&bounded, &intersection(&bounded, &child, &project)] {
        bind(profile, &scratch);
    }

    // Binding TMPDIR to the dropped project must not hide its inherited link.
    std::fs::remove_file(&source).unwrap();
    symlink(&current, &source).unwrap();
    let temp_with_reads = child;
    let parent = rooted(&project, Write, [entry(&scratch, Write), grant.clone()]);
    let child = rooted(&scratch, Write, [grant.clone()]);
    let bounded = intersection(&parent, &child, &project);
    let temp_only = intersection(&bounded, &temp_with_reads, &project);
    bind(&intersection(&temp_only, &child, &project), &scratch);
    let scratch_grant = bind(&bounded, &project);
    assert!(scratch_grant.read_only_subpaths.contains(&current));
}

#[cfg(unix)]
#[test]
fn shared_slash_tmp_compares_physical_grants_and_keeps_temp_provenance() {
    let temp = TempDir::new().unwrap();
    let root = canonical(&temp);
    let scratch = root.join("scratch");
    let alias = root.join("tmp");
    let settings = scratch.join("settings");
    std::fs::create_dir_all(&settings).unwrap();
    std::os::unix::fs::symlink(&scratch, &alias).unwrap();
    let grant = special(FileSystemSpecialPath::SlashTmp, Write);
    let entries = vec![root_read(), grant.clone(), entry(&settings, Read)];
    let mut policy = FileSystemSandboxPolicy::restricted(entries);
    // Supply the physical root of a symlinked /tmp.
    let literal = entry(&alias.canonicalize().unwrap(), Write);
    super::bind_slash_tmp(&mut policy, &grant.path, &literal.path);
    assert_eq!(
        [&scratch, &settings, &scratch.join("sibling")]
            .map(|p| policy.resolve_access_for_local_path_with_cwd(p, &root)),
        [Write, Read, Write]
    );
    let left = rooted(&root, Write, [grant.clone()]);
    let right = managed(vec![root_read(), grant.clone()]);
    let resumed = intersection(&left, &right, &root).file_system_sandbox_policy();
    assert!(resumed.entries.contains(&grant));

    // Dropping the write must not make a helper installed there trustworthy.
    let read_only = managed(vec![root_read()]);
    let revoked = intersection(&right, &read_only, &root).file_system_sandbox_policy();
    let tmp = absolute(Path::new("/tmp")).canonicalize().unwrap();
    assert!(revoked.entries.iter().any(|entry| {
        entry
            .inherited_metadata_source()
            .is_some_and(|source| source.parent().as_ref() == Some(&tmp))
    }));
    assert!(!revoked.can_write_local_path_with_cwd(&tmp.join("bin"), &root));

    // The temp boundary is significant even if both profiles already grant /.
    let broad = vec![
        special(FileSystemSpecialPath::Root, Write),
        grant.clone(),
        entry(Path::new("/etc"), Read),
    ];
    let mut narrower = broad.clone();
    narrower.push(entry(&settings, Read));
    let common =
        intersection(&managed(broad), &managed(narrower), &root).file_system_sandbox_policy();
    assert!(common.entries.contains(&grant));
    assert!(!common.can_write_local_path_with_cwd(&settings, &root));
    assert!(
        common
            .entries
            .iter()
            .any(|entry| { entry.inherited_metadata_source() == Some(&tmp.join(".git")) })
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_system_path_aliases_share_the_same_physical_permissions() {
    let temp = TempDir::new_in("/tmp").expect("workspace under system path alias");
    let canonical = canonical(&temp);
    let policy = FileSystemSandboxPolicy::restricted(vec![
        entry(Path::new("/private"), Read),
        special(FileSystemSpecialPath::SlashTmp, Write),
    ]);
    let scratch = [absolute(Path::new("/private/tmp"))];
    let grants = policy.resolve_for_seatbelt(&canonical, &scratch).unwrap().0;
    assert!(grants.writable_roots[0].is_path_writable(&canonical));
    let alias = absolute(
        &Path::new("/").join(
            canonical
                .as_path()
                .strip_prefix("/private")
                .expect("macOS alias"),
        ),
    );
    for access in [Read, Write] {
        let left = managed(vec![entry(alias.as_path(), access)]);
        let right = managed(vec![entry(canonical.as_path(), access)]);
        let policy = intersection(&left, &right, &canonical).file_system_sandbox_policy();
        assert_eq!(
            policy.resolve_access_for_local_path_with_cwd(canonical.as_path(), canonical.as_path()),
            access
        );
    }
    let policy = intersection(
        &workspace(&alias, Enabled),
        &workspace(&canonical, Restricted),
        &canonical,
    )
    .file_system_sandbox_policy();
    assert!(policy.can_write_local_path_with_cwd(canonical.as_path(), canonical.as_path()));
}
