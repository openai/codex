//! Verify bubblewrap arguments enforce filesystem, namespace, and network policies.

use super::*;

// Text-only fixtures still check the argv produced by the native renderer.
impl BwrapArgs {
    pub(crate) fn render(mut self, native_fd_binds: bool) -> std::io::Result<Self> {
        let proc_self_fd_access = self.proc_self_fd_access;
        let synthetic_mount_targets = std::mem::take(&mut self.synthetic_mount_targets);
        let (argv, preserved_files) = self.render_argv(native_fd_binds)?;
        Ok(Self {
            args: argv.into_iter().map(|s| s.into_string().unwrap()).collect(),
            mounts: Vec::new(),
            proc_self_fd_access,
            preserved_files,
            registry: None,
            synthetic_mount_targets,
        })
    }
}

fn create_filesystem_args(
    policy: &FileSystemSandboxPolicy,
    cwd: &Path,
    options: BwrapOptions<'_>,
) -> Result<BwrapArgs> {
    let plan = super::create_filesystem_args(policy, cwd, options)?;
    Ok(plan.render(/*native_fd_binds*/ true)?)
}

pub(super) fn create_bwrap_command_args(
    command: Vec<String>,
    policy: &FileSystemSandboxPolicy,
    cwd: &Path,
    command_cwd: &Path,
    options: BwrapOptions<'_>,
) -> Result<BwrapArgs> {
    let plan = super::create_bwrap_command_args(command, policy, cwd, command_cwd, options)?;
    Ok(plan.render(/*native_fd_binds*/ true)?)
}

use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::FileSystemAccessMode;
use codex_protocol::protocol::FileSystemPath;
use codex_protocol::protocol::FileSystemSandboxEntry;
use codex_protocol::protocol::FileSystemSandboxPolicy;
use codex_protocol::protocol::FileSystemSpecialPath;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use tempfile::TempDir;

#[test]
fn default_unreadable_glob_scan_has_no_depth_cap() {
    assert_eq!(BwrapOptions::default().glob_scan_max_depth, None);
}

#[test]
fn pid_inheritance_and_legacy_proc_modes_read_only() {
    assert_pid_namespace_args(&PermissionProfile::read_only().file_system_sandbox_policy());
}

#[test]
fn pid_inheritance_and_legacy_proc_modes_full_filesystem() {
    assert_pid_namespace_args(&FileSystemSandboxPolicy::unrestricted());
}

fn assert_pid_namespace_args(policy: &FileSystemSandboxPolicy) {
    for (mount_proc, inherit_pid_namespace) in [(true, false), (false, false), (false, true)] {
        let args = create_bwrap_command_args(
            vec!["/bin/true".to_string()],
            policy,
            Path::new("/"),
            Path::new("/"),
            BwrapOptions {
                mount_proc,
                inherit_pid_namespace,
                network_mode: BwrapNetworkMode::Isolated,
                ..Default::default()
            },
        )
        .expect("create bwrap args")
        .args;

        assert_eq!(
            args.iter().any(|arg| arg == "--unshare-pid"),
            !inherit_pid_namespace
        );
        assert_eq!(args.iter().any(|arg| arg == "--proc"), mount_proc);
        assert!(args.iter().any(|arg| arg == "--unshare-user"));
        assert!(args.iter().any(|arg| arg == "--unshare-ipc"));
        assert!(args.iter().any(|arg| arg == "--unshare-net"));
        assert!(args.windows(2).any(|args| args == ["--cap-drop", "ALL"]));
    }
}

fn unreadable_glob_entry(pattern: String) -> FileSystemSandboxEntry {
    FileSystemSandboxEntry {
        path: FileSystemPath::GlobPattern { pattern },
        access: FileSystemAccessMode::Deny,
        missing_path_behavior: None,
    }
}

fn default_policy_with_unreadable_glob(pattern: String) -> FileSystemSandboxPolicy {
    let mut policy = FileSystemSandboxPolicy::default();
    policy.entries.push(unreadable_glob_entry(pattern));
    policy
}

#[test]
fn proc_self_fd_access_follows_masks_and_the_final_proc_mount() {
    for (denied, mount_proc, expected) in [
        ("/proc/cpuinfo", false, ProcAccess::Inherited),
        ("/proc/self/environ", false, ProcAccess::Inherited),
        ("/proc/self/fd", false, ProcAccess::Hidden),
        ("/proc", false, ProcAccess::Hidden),
        ("/etc/passwd", true, ProcAccess::Fresh),
    ] {
        let mut policy = FileSystemSandboxPolicy::read_only();
        let denied_path = AbsolutePathBuf::from_absolute_path(denied).expect("absolute path");
        policy.entries.push(FileSystemSandboxEntry::new(
            denied_path.into(),
            FileSystemAccessMode::Deny,
        ));
        if denied == "/proc" {
            let error = create_filesystem_args(&policy, Path::new("/"), BwrapOptions::default())
                .unwrap_err();
            let message = error.to_string();
            assert!(message.contains("deny-read path /proc with a fresh procfs"));
        }
        let plan = create_filesystem_args(
            &policy,
            Path::new("/"),
            BwrapOptions {
                mount_proc,
                ..Default::default()
            },
        )
        .expect("build mount plan");
        assert_eq!(plan.proc_self_fd_access, expected, "{denied}");
    }
    let proc = AbsolutePathBuf::from_absolute_path("/proc").unwrap();
    let read = FileSystemSandboxEntry::new(proc.into(), FileSystemAccessMode::Read);
    let policy = FileSystemSandboxPolicy::restricted(vec![read]);
    let wsl = BwrapOptions {
        mount_proc: false,
        mask_wsl_interop: true,
        ..Default::default()
    };
    let args = create_filesystem_args(&policy, Path::new("/"), wsl).unwrap();
    assert_eq!(bind_count(&args, "/proc"), 0);
    assert!(args.args.windows(2).any(|w| w == ["--tmpfs", "/proc"]));
}

#[test]
fn full_disk_write_full_network_returns_unwrapped_command() {
    let command = vec!["/bin/true".to_string()];
    let args = create_bwrap_command_args(
        command.clone(),
        &FileSystemSandboxPolicy::unrestricted(),
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: true,
            network_mode: BwrapNetworkMode::FullAccess,
            ..Default::default()
        },
    )
    .expect("create bwrap args");

    assert_eq!(args.args, command);
}

#[test]
fn full_disk_write_proxy_only_keeps_full_filesystem_but_unshares_network() {
    let command = vec!["/bin/true".to_string()];
    let args = create_bwrap_command_args(
        command,
        &FileSystemSandboxPolicy::unrestricted(),
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: true,
            network_mode: BwrapNetworkMode::ProxyOnly,
            ..Default::default()
        },
    )
    .expect("create bwrap args");

    assert_eq!(
        args.args,
        vec![
            "--new-session".to_string(),
            "--die-with-parent".to_string(),
            "--bind".to_string(),
            "/".to_string(),
            "/".to_string(),
            "--dev".to_string(),
            "/dev".to_string(),
            "--bind-try".to_string(),
            "/dev/shm".to_string(),
            "/dev/shm".to_string(),
            "--proc".to_string(),
            "/proc".to_string(),
            "--unshare-user".to_string(),
            "--unshare-ipc".to_string(),
            "--unshare-pid".to_string(),
            "--unshare-net".to_string(),
            "--cap-drop".to_string(),
            "ALL".to_string(),
            "--".to_string(),
            "/bin/true".to_string(),
        ]
    );
}

#[test]
fn full_disk_write_with_unreadable_glob_still_wraps_and_masks_match() {
    let temp_dir = TempDir::new().expect("temp dir");
    let root_env = temp_dir.path().join(".env");
    std::fs::write(&root_env, "secret").expect("write env");
    let root_alias = temp_dir.path().join("root-alias");
    std::os::unix::fs::symlink("/", &root_alias).expect("create root symlink");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        unreadable_glob_entry(format!("{}/**/*.env", temp_dir.path().display())),
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(root_alias)
                .expect("absolute root alias")
                .into(),
            FileSystemAccessMode::Write,
        ),
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::try_from("/dev/zero")
                .expect("device path")
                .into(),
            FileSystemAccessMode::Deny,
        ),
    ]);
    let command = vec!["/bin/true".to_string()];

    let args = create_bwrap_command_args(
        command.clone(),
        &policy,
        temp_dir.path(),
        temp_dir.path(),
        BwrapOptions::default(),
    )
    .expect("create bwrap args");

    assert_ne!(
        args.args, command,
        "full-write policy with unreadable globs must still use bwrap"
    );
    assert_file_masked(&args.args, &root_env);
    assert_file_masked(&args.args, Path::new("/dev/zero"));
    assert!(has_bind(&args, "--bind-fd", "/"));
    assert_eq!(
        args.args
            .windows(3)
            .filter(|a| matches!(a[0].as_str(), "--bind" | "--bind-fd") && a[2] == "/")
            .count(),
        1,
    );
    let writable_root = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--bind-fd", "/"))
        .expect("writable root");
    let devices = args
        .args
        .windows(5)
        .rposition(|window| window == ["--dev", "/dev", "--bind-try", "/dev/shm", "/dev/shm"])
        .expect("minimal device tree with shared memory");
    let device_mask = args
        .args
        .windows(3)
        .position(|window| window[0] == "--ro-bind-data" && window[2] == "/dev/zero")
        .expect("explicit device deny mask");
    assert!(writable_root < devices && devices < device_mask);
}

#[cfg(unix)]
#[test]
fn only_restricted_filesystems_chdir_to_canonical_command_cwd() {
    let temp_dir = TempDir::new().expect("temp dir");
    let real_root = temp_dir.path().join("real");
    let real_subdir = real_root.join("subdir");
    let link_root = temp_dir.path().join("link");
    std::fs::create_dir_all(&real_subdir).expect("create real subdir");
    std::os::unix::fs::symlink(&real_root, &link_root).expect("create symlinked root");

    let sandbox_policy_cwd = AbsolutePathBuf::from_absolute_path(&link_root)
        .expect("absolute symlinked root")
        .to_path_buf();
    let command_cwd = link_root.join("subdir");
    let canonical_command_cwd = real_subdir
        .canonicalize()
        .expect("canonicalize command cwd");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Minimal,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
            },
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
    ]);

    let wrap = |policy: &FileSystemSandboxPolicy| {
        create_bwrap_command_args(
            vec!["/bin/true".to_string()],
            policy,
            sandbox_policy_cwd.as_path(),
            &command_cwd,
            BwrapOptions {
                // Managed networking needs bubblewrap even with full disk access.
                network_mode: BwrapNetworkMode::ProxyOnly,
                ..Default::default()
            },
        )
        .expect("create bwrap args")
    };
    let full = wrap(&FileSystemSandboxPolicy::unrestricted());
    assert!(full.args.iter().any(|arg| arg == "--unshare-net"));
    assert!(!full.args.iter().any(|arg| arg == "--chdir"));

    let args = wrap(&policy);
    let canonical_sandbox_cwd = path_to_string(
        &real_root
            .canonicalize()
            .expect("canonicalize sandbox policy cwd"),
    );
    let canonical_command_cwd = path_to_string(&canonical_command_cwd);
    let link_sandbox_cwd = path_to_string(&link_root);
    let link_command_cwd = path_to_string(&command_cwd);

    assert!(
        args.args
            .windows(2)
            .any(|window| { window == ["--chdir", canonical_command_cwd.as_str()] })
    );
    assert!(has_bind(&args, "--ro-bind-fd", &canonical_sandbox_cwd));
    assert!(
        !args
            .args
            .windows(2)
            .any(|window| { window == ["--chdir", link_command_cwd.as_str()] })
    );
    assert_eq!(bind_count(&args, &link_sandbox_cwd), 0);
}

#[cfg(unix)]
#[test]
fn symlinked_writable_roots_bind_real_target_and_remap_carveouts() {
    let temp_dir = TempDir::new().expect("temp dir");
    let real_root = temp_dir.path().join("real");
    let link_root = temp_dir.path().join("link");
    let blocked = real_root.join("sub/blocked");
    std::fs::create_dir_all(&blocked).expect("create blocked dir");
    std::os::unix::fs::symlink(&real_root, &link_root).expect("create symlinked root");

    let link_root =
        AbsolutePathBuf::from_absolute_path(&link_root).expect("absolute symlinked root");
    let link_blocked = link_root.join("sub/blocked");
    let real_root_str = path_to_string(&real_root);
    let real_blocked_str = path_to_string(&blocked);
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: link_root.into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: link_blocked.into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");

    assert!(has_bind(&args, "--bind-fd", &real_root_str));
    assert!(args.args.windows(6).any(|window| {
        window
            == [
                "--perms",
                "000",
                "--tmpfs",
                real_blocked_str.as_str(),
                "--remount-ro",
                real_blocked_str.as_str(),
            ]
    }));
    let sub = real_root.join("sub");
    // Retarget the alias after selecting the physical root but before planning the mask.
    let roots = policy.get_writable_roots_with_cwd(temp_dir.path());
    let root = &roots[0];
    let mut sources = MountSources::default();
    let source = sources.pin(&root.root).unwrap();
    let bind = Op::Write(Source::Fd(Arc::clone(&source.file))).at(&real_root);
    let mut plan = Vec::new();
    sources.bind(&mut plan, bind).unwrap();
    std::fs::remove_file(&root.root).unwrap();
    std::os::unix::fs::symlink(temp_dir.path(), &root.root).unwrap();
    // The host path names an empty replacement during ancestor planning.
    let original = temp_dir.path().join("original");
    fs::rename(&real_root, &original).unwrap();
    fs::create_dir(&real_root).unwrap();
    let mut parents = BTreeSet::new();
    let mut missing = HashSet::new();
    let lookup = |p: &Path| sources.file_type(p, &plan);
    let mask = plan_read_only_mount(
        root,
        &real_root,
        &root.root.join("sub/blocked"),
        lookup,
        &mut parents,
        &mut missing,
    )
    .unwrap();
    fs::rename(&original, &real_root).unwrap();
    assert_eq!(mask, blocked);
    assert_eq!(parents, BTreeSet::from([sub.clone()]));
    let moved = real_root.join("moved");
    std::fs::rename(&sub, &moved).unwrap();
    let bind = args
        .args
        .windows(3)
        .find(|w| w[0] == "--bind-fd" && w[2] == path_to_string(&sub))
        .unwrap();
    assert_eq!(
        std::fs::read_link(format!("/proc/self/fd/{}", bind[1])).unwrap(),
        moved
    );

    // If sub reappears, the final denial cannot safely slide below its skipped bind.
    let mask = plan_read_only_mount(
        root,
        &real_root,
        &blocked,
        lookup,
        &mut parents,
        &mut missing,
    )
    .unwrap();
    assert_eq!(mask, sub);
    check_mask_ancestors(&missing, &[Op::Tmpfs(Some(0)).at(mask)]).unwrap();
    check_mask_ancestors(&missing, &[Op::Tmpfs(Some(0)).at(blocked)])
        .expect_err("the parent of this mask can be renamed");
}

#[cfg(unix)]
#[test]
fn writable_roots_under_symlinked_ancestors_bind_real_target() {
    let temp_dir = TempDir::new().expect("temp dir");
    let logical_home = temp_dir.path().join("home");
    let real_codex = temp_dir.path().join("real-codex");
    let logical_codex = logical_home.join(".codex");
    let real_memories = real_codex.join("memories");
    let logical_memories = logical_codex.join("memories");
    std::fs::create_dir_all(&logical_home).expect("create logical home");
    std::fs::create_dir_all(&real_memories).expect("create memories dir");
    std::os::unix::fs::symlink(&real_codex, &logical_codex).expect("create symlinked codex home");

    let logical_memories_root =
        AbsolutePathBuf::from_absolute_path(&logical_memories).expect("absolute memories");
    let real_memories_str = path_to_string(&real_memories);
    let logical_memories_str = path_to_string(&logical_memories);
    let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: logical_memories_root.into(),
        access: FileSystemAccessMode::Write,
        missing_path_behavior: None,
    }]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");

    assert!(has_bind(&args, "--bind-fd", &real_memories_str));
    assert_eq!(bind_count(&args, &logical_memories_str), 0);
}

#[cfg(unix)]
#[test]
fn protected_symlinked_directory_subpaths_fail_closed() {
    let temp_dir = TempDir::new().expect("temp dir");
    let root = temp_dir.path().join("root");
    let agents_target = root.join("agents-target");
    let agents_link = root.join(".agents");
    std::fs::create_dir_all(&agents_target).expect("create agents target");
    std::os::unix::fs::symlink(&agents_target, &agents_link).expect("create symlinked .agents");

    let root = AbsolutePathBuf::from_absolute_path(&root).expect("absolute root");
    let agents_link_str = path_to_string(&agents_link);
    let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: root.into(),
        access: FileSystemAccessMode::Write,
        missing_path_behavior: None,
    }]);

    let err = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect_err("protected symlinked subpath should fail closed");
    let message = err.to_string();

    assert!(
        message.contains("cannot enforce sandbox read-only path"),
        "{message}"
    );
    assert!(message.contains(&agents_link_str), "{message}");
}

#[cfg(unix)]
#[test]
fn symlinked_writable_roots_nested_symlink_escape_paths_fail_closed() {
    let temp_dir = TempDir::new().expect("temp dir");
    let real_root = temp_dir.path().join("real");
    let link_root = temp_dir.path().join("link");
    let outside = temp_dir.path().join("outside-private");
    let linked_private = real_root.join("linked-private");
    std::fs::create_dir_all(&real_root).expect("create real root");
    std::fs::create_dir_all(&outside).expect("create outside dir");
    std::os::unix::fs::symlink(&real_root, &link_root).expect("create symlinked root");
    std::os::unix::fs::symlink(&outside, &linked_private).expect("create nested escape symlink");

    let link_root =
        AbsolutePathBuf::from_absolute_path(&link_root).expect("absolute symlinked root");
    let link_private = link_root.join("linked-private");
    let real_linked_private_str = path_to_string(&linked_private);
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: link_root.into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: link_private.into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let err = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect_err("deny-read path crossing writable symlink should fail closed");
    let message = err.to_string();

    assert!(
        message.contains("cannot enforce sandbox deny-read path"),
        "{message}"
    );
    assert!(message.contains(&real_linked_private_str), "{message}");
}

#[test]
fn registry_protection_precedes_denied_parent_mask() {
    let registry_root = synthetic_mount_registry_root();
    let temp_root = registry_root.parent().expect("registry parent");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: AbsolutePathBuf::try_from(temp_root)
                .expect("absolute temp root")
                .into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, Path::new("/"), BwrapOptions::default())
        .expect("filesystem args");
    let registry_path = path_to_string(&registry_root);
    let temp_path = path_to_string(temp_root);
    let registry_bind = args
        .args
        .windows(3)
        .position(|args| args == ["--ro-bind", registry_path.as_str(), registry_path.as_str()]);
    let temp_mask = args
        .args
        .windows(2)
        .position(|args| args == ["--tmpfs", temp_path.as_str()]);
    assert!(
        registry_bind.expect("registry read-only bind") < temp_mask.expect("temp deny mask"),
        "registry protection must not reopen denied temp paths"
    );
}

#[test]
fn missing_read_only_subpath_uses_empty_file_bind_data() {
    let temp_dir = TempDir::new().expect("temp dir");
    let workspace = temp_dir.path().join("workspace");
    let blocked = workspace.join("blocked");
    let second_blocked = workspace.join("second-blocked");
    std::fs::create_dir_all(&workspace).expect("create workspace");

    let workspace_root =
        AbsolutePathBuf::from_absolute_path(&workspace).expect("absolute workspace");
    let blocked_root = AbsolutePathBuf::from_absolute_path(&blocked).expect("absolute blocked");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: workspace_root.into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked_root.into(),
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: AbsolutePathBuf::from_absolute_path(&second_blocked)
                .expect("absolute second blocked")
                .into(),
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");

    assert_empty_file_bound_without_perms(&args.args, &blocked);
    assert_empty_file_bound_without_perms(&args.args, &second_blocked);
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".git"));
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".agents"));
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".codex"));
    assert_preserved_mount_fds(&args, /*data_mounts*/ 2);
    assert_eq!(
        synthetic_mount_target_paths(&args),
        vec![
            blocked.clone(),
            second_blocked.clone(),
            workspace.join(".git"),
            workspace.join(".agents"),
            workspace.join(".codex"),
            workspace.join(".aws"),
        ]
    );
    assert!(
        !blocked.exists() && !second_blocked.exists(),
        "missing path mask should not materialize host-side metadata paths at arg construction time",
    );

    // Another command can have created a placeholder under an arbitrary name.
    File::create(&blocked).unwrap();
    let concurrent =
        create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default()).unwrap();
    assert_eq!(
        synthetic_mount_target_paths(&concurrent),
        synthetic_mount_target_paths(&args)
    );
    assert!(concurrent.synthetic_mount_targets[0].preserves_pre_existing_path());
}

#[test]
fn transient_empty_preserved_file_uses_empty_file_bind_data() {
    let temp_dir = TempDir::new().expect("temp dir");
    let workspace = temp_dir.path().join("workspace");
    let dot_git = workspace.join(".git");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    File::create(&dot_git).expect("create empty .git file");

    let workspace_root =
        AbsolutePathBuf::from_absolute_path(&workspace).expect("absolute workspace");
    let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: workspace_root.into(),
        access: FileSystemAccessMode::Write,
        missing_path_behavior: None,
    }]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let dot_git_str = path_to_string(&dot_git);

    assert_empty_file_bound_without_perms(&args.args, &dot_git);
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".agents"));
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".codex"));
    assert_eq!(
        synthetic_mount_target_paths(&args),
        vec![
            dot_git.clone(),
            workspace.join(".agents"),
            workspace.join(".codex"),
            workspace.join(".aws"),
        ]
    );
    assert_eq!(
        bind_count(&args, &dot_git_str),
        0,
        "transient empty preserved file should not be treated as a stable bind source",
    );
    let metadata = std::fs::symlink_metadata(&dot_git).expect("stat .git");
    assert!(
        args.synthetic_mount_targets[0].matches(&metadata),
        "pre-existing empty preserved files must not be cleaned up as synthetic targets",
    );
}

#[test]
fn missing_child_git_under_parent_repo_is_mounted_read_only() {
    let temp_dir = TempDir::new().expect("temp dir");
    let repo = temp_dir.path().join("repo");
    let workspace = repo.join("workspace");
    let dot_git = workspace.join(".git");
    std::fs::create_dir_all(repo.join(".git")).expect("create parent .git");
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    std::fs::create_dir_all(&workspace).expect("create workspace");

    let workspace_root =
        AbsolutePathBuf::from_absolute_path(&workspace).expect("absolute workspace");
    let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: workspace_root.into(),
        access: FileSystemAccessMode::Write,
        missing_path_behavior: None,
    }]);

    let args = create_filesystem_args(&policy, &workspace, BwrapOptions::default())
        .expect("filesystem args");
    assert_empty_directory_mounted_read_only(&args.args, &dot_git);
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".agents"));
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".codex"));
    assert_eq!(
        synthetic_mount_target_paths(&args),
        vec![
            workspace.join(".codex"),
            dot_git,
            workspace.join(".agents"),
            workspace.join(".aws"),
        ],
    );
}

#[cfg(unix)]
#[test]
fn symlinked_missing_child_git_under_parent_repo_mounts_effective_path_read_only() {
    let temp_dir = TempDir::new().expect("temp dir");
    let repo = temp_dir.path().join("repo");
    let workspace = repo.join("workspace");
    let link_repo = temp_dir.path().join("link-repo");
    let link_workspace = link_repo.join("workspace");
    let dot_git = workspace.join(".git");
    std::fs::create_dir_all(repo.join(".git")).expect("create parent .git");
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    std::os::unix::fs::symlink(&repo, &link_repo).expect("create symlinked repo");

    let link_workspace_root =
        AbsolutePathBuf::from_absolute_path(&link_workspace).expect("absolute symlinked workspace");
    let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: link_workspace_root.into(),
        access: FileSystemAccessMode::Write,
        missing_path_behavior: None,
    }]);

    let args = create_filesystem_args(&policy, &link_workspace, BwrapOptions::default())
        .expect("filesystem args");
    assert_empty_directory_mounted_read_only(&args.args, &dot_git);
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".agents"));
    assert_empty_directory_mounted_read_only(&args.args, &workspace.join(".codex"));
    assert_eq!(
        synthetic_mount_target_paths(&args),
        vec![
            workspace.join(".codex"),
            dot_git,
            workspace.join(".agents"),
            workspace.join(".aws"),
        ],
    );
}

#[test]
fn ignores_missing_writable_roots() {
    let temp_dir = TempDir::new().expect("temp dir");
    let existing_root = temp_dir.path().join("existing");
    let missing_root = temp_dir.path().join("missing");
    std::fs::create_dir(&existing_root).expect("create existing root");

    let policy = FileSystemSandboxPolicy::workspace_write(
        &[
            AbsolutePathBuf::try_from(existing_root.as_path()).expect("absolute existing root"),
            AbsolutePathBuf::try_from(missing_root.as_path()).expect("absolute missing root"),
        ],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let missing_root = path_to_string(&missing_root);

    assert!(
        has_bind(&args, "--bind-fd", &path_to_string(&existing_root)),
        "existing writable root should be rebound writable",
    );
    assert!(
        !args.args.iter().any(|arg| arg == &missing_root),
        "missing writable root should be skipped",
    );

    // A mounted root still needs a complete metadata walk.
    let existing_root = Path::new(&existing_root);
    let source = existing_root.join(".codex");
    std::os::unix::fs::symlink("x".repeat(256), &source)
        .expect("create unresolvable metadata link");
    let err = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect_err("invalid metadata under a mounted root must stop launch");
    assert!(
        matches!(err.details(), codex_protocol::error::CodexErrorDetails::Io(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG)),
        "{err:?}"
    );

    std::fs::remove_file(source).unwrap();
    let former = TempDir::new().unwrap();
    let source = former.path().join(".codex");
    let raw = existing_root.join(OsString::from_vec(b"settings-\xff".to_vec()));
    std::os::unix::fs::symlink(&raw, &source).unwrap();
    let mut policy = policy;
    policy.entries.push(FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::InheritedMetadata {
                source: AbsolutePathBuf::try_from(source).unwrap(),
            },
        },
        FileSystemAccessMode::Deny,
    ));
    for existing in [false, true] {
        if existing {
            std::fs::write(&raw, "original").unwrap();
        }
        let err = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
            .expect_err("never mount a lossy replacement name");
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }
}

#[test]
fn inaccessible_denial_is_only_harmless_outside_the_mounts() {
    use std::os::unix::fs::DirBuilderExt;

    let temp = TempDir::new().unwrap();
    let root = AbsolutePathBuf::try_from(temp.path()).unwrap();
    let hidden = root.join("hidden");
    fs::DirBuilder::new().mode(0o000).create(&hidden).unwrap();
    let denied = hidden.join("private");
    if !fs::metadata(&denied).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied) {
        return; // Privileged test runners can traverse the directory.
    }
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let mut policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(work.clone().into(), FileSystemAccessMode::Read),
        FileSystemSandboxEntry::new(denied.into(), FileSystemAccessMode::Deny),
    ]);
    create_filesystem_args(&policy, &work, BwrapOptions::default()).unwrap();
    policy.entries.push(FileSystemSandboxEntry::new(
        hidden.clone().into(),
        FileSystemAccessMode::Read,
    ));
    let result = create_filesystem_args(&policy, &work, BwrapOptions::default());
    fs::remove_dir(hidden).unwrap();
    assert!(result.is_err());
}

#[test]
fn missing_denials_keep_masks_for_mutable_parents_and_unpinned_ancestors() {
    use FileSystemAccessMode::Deny;
    use FileSystemAccessMode::Write;
    use std::os::unix::fs::DirBuilderExt;

    const READ_ONLY_DIR: u32 = 0o555;
    let temp = TempDir::new_in("/tmp").unwrap();
    let owned = temp.path().join("owned");
    fs::DirBuilder::new()
        .mode(READ_ONLY_DIR)
        .create(&owned)
        .unwrap();
    let name = temp.path().file_name().unwrap();
    let bin_secret = Path::new("/usr/bin").join(name);
    let shared = Path::new("/tmp").join(name).with_extension("missing");
    let private = owned.join("secret");
    let entry = |path: &Path, access| {
        FileSystemSandboxEntry::new(AbsolutePathBuf::try_from(path).unwrap().into(), access)
    };
    let mut policy = FileSystemSandboxPolicy::read_only();
    policy.entries.extend([
        entry(Path::new("/usr/bin"), Write),
        entry(Path::new("/tmp"), Write),
        entry(&bin_secret, Deny),
        entry(&shared, Deny),
        entry(&private, Deny),
    ]);
    let plan = create_filesystem_args(&policy, temp.path(), BwrapOptions::default()).unwrap();
    // Keep the mask when /usr/bin is pinned but /usr has no mount of its own.
    assert!(has_bind(&plan, "--bind-fd", "/usr/bin"));
    assert_empty_file_bound_without_perms(&plan.args, &bin_secret);
    // The command can write to /tmp directly and chmod its own directory.
    assert_empty_file_bound_without_perms(&plan.args, &shared);
    assert_empty_file_bound_without_perms(&plan.args, &private);
}

#[test_case::test_case("settings", &["settings/one", "settings/two"]; "shared missing parent")]
#[test_case::test_case(".aws", &[".aws/credentials-dir"]; "missing protected parent")]
fn missing_denials_share_one_visible_mask(parent: &str, denied: &[&str]) {
    let temp = TempDir::new().unwrap();
    let workspace = AbsolutePathBuf::try_from(temp.path()).unwrap();
    let mut policy = FileSystemSandboxPolicy::workspace_write(
        std::slice::from_ref(&workspace),
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    for path in denied {
        policy.entries.push(FileSystemSandboxEntry::new(
            workspace.join(path).into(),
            FileSystemAccessMode::Deny,
        ));
    }
    let plan = create_filesystem_args(&policy, temp.path(), BwrapOptions::default()).unwrap();
    let parent = temp.path().join(parent);
    let targets: Vec<_> = plan
        .synthetic_mount_targets
        .iter()
        .map(SyntheticMountTarget::path)
        .filter(|path| path.starts_with(&parent))
        .collect();
    assert_eq!(targets, vec![parent.as_path()]);
    assert_empty_directory_mounted_read_only(&plan.args, &parent);
}

#[test]
fn missing_project_root_metadata_carveouts_use_metadata_path_masks() {
    let temp_dir = TempDir::new().expect("temp dir");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
            },
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(Some(".git".into())),
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(Some(".agents".into())),
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(Some(".codex".into())),
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let dot_git = path_to_string(&temp_dir.path().join(".git"));
    let dot_agents = path_to_string(&temp_dir.path().join(".agents"));
    let dot_codex = path_to_string(&temp_dir.path().join(".codex"));

    assert_empty_directory_mounted_read_only(&args.args, Path::new(&dot_git));
    assert_empty_directory_mounted_read_only(&args.args, Path::new(&dot_agents));
    assert_empty_directory_mounted_read_only(&args.args, Path::new(&dot_codex));
    assert_preserved_mount_fds(&args, /*data_mounts*/ 0);
    let synthetic_targets = synthetic_mount_target_paths(&args);
    assert!(synthetic_targets.contains(&PathBuf::from(&dot_git)));
    assert!(synthetic_targets.contains(&PathBuf::from(&dot_agents)));
    assert!(synthetic_targets.contains(&PathBuf::from(&dot_codex)));
}

#[test]
fn missing_user_project_root_subpath_rules_are_still_enforced() {
    let temp_dir = TempDir::new().expect("temp dir");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
            },
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(Some(".vscode".into())),
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(Some(".secrets".into())),
            },
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let dot_vscode = path_to_string(&temp_dir.path().join(".vscode"));
    let dot_secrets = path_to_string(&temp_dir.path().join(".secrets"));

    assert_empty_file_bound_without_perms(&args.args, Path::new(&dot_vscode));
    assert_empty_file_bound_without_perms(&args.args, Path::new(&dot_secrets));
}

#[test]
fn mounts_dev_before_writable_dev_binds() {
    let sandbox_policy = FileSystemSandboxPolicy::workspace_write(
        &[AbsolutePathBuf::try_from(Path::new("/dev")).expect("/dev path")],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );

    let args = create_filesystem_args(&sandbox_policy, Path::new("/"), BwrapOptions::default())
        .expect("bwrap fs args");
    assert_preserved_mount_fds(&args, /*data_mounts*/ 0);
    assert_eq!(
        synthetic_mount_target_paths(&args),
        vec![
            PathBuf::from("/.aws"),
            PathBuf::from("/.git"),
            PathBuf::from("/.agents"),
            PathBuf::from("/.codex"),
            PathBuf::from("/dev/.git"),
            PathBuf::from("/dev/.agents"),
            PathBuf::from("/dev/.codex"),
            PathBuf::from("/dev/.aws"),
        ]
    );
    let dev_mounts = args
        .args
        .windows(2)
        .enumerate()
        .filter_map(|(index, args)| (args == ["--dev", "/dev"]).then_some(index))
        .collect::<Vec<_>>();
    let [initial_dev_mount, restored_dev_mount] = dev_mounts.as_slice() else {
        panic!("expected exactly two /dev mounts, got {dev_mounts:?}");
    };
    let root_bind = args
        .args
        .windows(3)
        .position(|args| is_pinned_bind(args, "--bind-fd", "/"))
        .expect("root bind");
    let dev_bind = args
        .args
        .windows(3)
        .position(|args| is_pinned_bind(args, "--bind-fd", "/dev"))
        .expect("/dev bind");
    assert!(*initial_dev_mount < root_bind && root_bind < *restored_dev_mount);
    assert!(*restored_dev_mount < dev_bind);
}

#[test]
fn non_utf8_daemon_socket_mask_path_is_rejected() {
    let mut proc_self_fd_access = ProcAccess::Inherited;
    let daemon_directory = PathBuf::from(OsString::from_vec(b"/tmp/codex-daemon-\xff".to_vec()));
    assert!(
        finish_bind(
            &mut Vec::new(),
            &mut proc_self_fd_access,
            Path::new("/"),
            Path::new("/"),
            &BTreeSet::from([daemon_directory]),
        )
        .is_err()
    );
}

#[test]
fn read_only_tmp_carveout_keeps_daemon_sockets_masked() {
    let policy = FileSystemSandboxPolicy::restricted(
        [
            ("/", FileSystemAccessMode::Write),
            ("/tmp", FileSystemAccessMode::Read),
        ]
        .into_iter()
        .map(|(path, access)| {
            FileSystemSandboxEntry::new(
                AbsolutePathBuf::from_absolute_path(path).unwrap().into(),
                access,
            )
        })
        .collect(),
    );
    let args = create_filesystem_args(&policy, Path::new("/"), BwrapOptions::default())
        .expect("filesystem args");
    let tmp_bind = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--ro-bind-fd", "/tmp"))
        .expect("read-only tmp bind");
    let daemon_directory = path_to_string(&codex_uds::shared_daemon_socket_directory().unwrap());
    assert_eq!(
        &args.args[tmp_bind + 3..tmp_bind + 9],
        [
            "--perms",
            "000",
            "--tmpfs",
            &daemon_directory,
            "--remount-ro",
            &daemon_directory
        ],
    );
}

#[test]
fn restricted_read_only_uses_scoped_read_roots_instead_of_erroring() {
    let temp_dir = TempDir::new().expect("temp dir");
    let readable_root = temp_dir.path().join("readable");
    std::fs::create_dir(&readable_root).expect("create readable root");

    let mut policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: AbsolutePathBuf::try_from(readable_root.as_path())
            .expect("absolute readable root")
            .into(),
        access: FileSystemAccessMode::Read,
        missing_path_behavior: None,
    }]);

    let native = temp_dir.path().join(OsString::from_vec(vec![0xff]));
    let alias = AbsolutePathBuf::try_from(temp_dir.path().join("alias")).unwrap();
    fs::create_dir(&native).unwrap();
    std::os::unix::fs::symlink(&native, &alias).unwrap();
    let grant = FileSystemSandboxEntry::new(alias.clone().into(), FileSystemAccessMode::Read);
    policy.entries.push(grant);
    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");

    assert_eq!(args.args[0..4], ["--tmpfs", "/", "--dev", "/dev"]);

    let readable_root_str = path_to_string(&readable_root);
    assert!(has_bind(&args, "--ro-bind-fd", &readable_root_str));
    assert!(has_bind(&args, "--ro-bind-fd", alias.to_str().unwrap()));
    let denied = AbsolutePathBuf::try_from(readable_root.join("denied")).unwrap();
    let restriction = FileSystemSandboxEntry::new(denied.into(), FileSystemAccessMode::Deny);
    policy.entries.push(restriction);
    fs::write(readable_root.join("denied"), "private").unwrap();
    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default()).unwrap();
    assert!(has_bind(&args, "--ro-bind-fd", alias.to_str().unwrap()));

    policy.entries[1].access = FileSystemAccessMode::Write;
    for (native_fds, flag) in [(true, "--bind-fd"), (false, "--bind")] {
        let mut plan =
            super::create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
                .unwrap();
        plan.args
            .extend(["--", "helper", "--apply-seccomp-then-exec"].map(String::from));
        let (argv, _files) = plan.render_argv(native_fds).unwrap();
        assert!(
            argv.windows(3)
                .any(|a| a[0] == flag && a[2] == native.as_os_str())
        );
        let verified = argv.windows(2).any(|a| {
            a[0] == "--verify-fd-mount"
                && a[1].as_encoded_bytes().splitn(2, |&b| b == b':').nth(1)
                    == Some(native.as_os_str().as_encoded_bytes())
        });
        assert_eq!(verified, !native_fds);
    }
}

#[test]
fn restricted_read_only_with_platform_defaults_includes_usr_when_present() {
    let temp_dir = TempDir::new().expect("temp dir");
    let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
        path: FileSystemPath::Special {
            value: FileSystemSpecialPath::Minimal,
        },
        access: FileSystemAccessMode::Read,
        missing_path_behavior: None,
    }]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");

    assert!(
        args.args
            .starts_with(&["--tmpfs".to_string(), "/".to_string()])
    );

    if Path::new("/usr").exists() {
        assert!(
            args.args
                .windows(3)
                .any(|window| window == ["--ro-bind", "/usr", "/usr"])
        );
    }
}

#[test]
fn split_policy_reapplies_unreadable_carveouts_after_writable_binds() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writable_root = temp_dir.path().join("workspace");
    let blocked = writable_root.join("blocked");
    std::fs::create_dir_all(blocked.join("child")).expect("create blocked child");
    let writable_root =
        AbsolutePathBuf::from_absolute_path(&writable_root).expect("absolute writable root");
    let blocked = AbsolutePathBuf::from_absolute_path(&blocked).expect("absolute blocked dir");
    let writable_root_str = path_to_string(writable_root.as_path());
    let blocked_str = path_to_string(blocked.as_path());
    let child = blocked.join("child");
    let overlay_path = writable_root.join("generated.conf");
    fs::write(&overlay_path, "host contents").unwrap();
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: writable_root.into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked.into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry::new(child.clone().into(), FileSystemAccessMode::Read),
        FileSystemSandboxEntry::new(overlay_path.clone().into(), FileSystemAccessMode::Read),
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");

    assert!(!args.args.contains(&path_to_string(&child)));
    let destination = overlay_path.to_str().unwrap();
    assert!(has_bind(&args, "--ro-bind-fd", destination));
    let overlay = Op::ReadOnlyBytes(b"generated").at(overlay_path.as_path());
    let options = BwrapOptions {
        file_overlay: Some(&overlay),
        ..Default::default()
    };
    let mut sandbox_policy = policy;
    for access in [FileSystemAccessMode::Read, FileSystemAccessMode::Write] {
        sandbox_policy.entries.last_mut().unwrap().access = access;
        let sandbox = create_filesystem_args(&sandbox_policy, temp_dir.path(), options).unwrap();
        let binds: Vec<_> = sandbox
            .args
            .windows(3)
            .filter(|args| args[2] == destination && args[0].contains("bind"))
            .collect();
        assert_eq!(binds, vec![["--ro-bind", "/dev/null", destination]]);
    }
    let blocked_mask_index = args
        .args
        .windows(6)
        .position(|window| {
            window
                == [
                    "--perms",
                    "000",
                    "--tmpfs",
                    blocked_str.as_str(),
                    "--remount-ro",
                    blocked_str.as_str(),
                ]
        })
        .expect("blocked directory should be remounted unreadable");

    let writable_root_bind_index = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--bind-fd", writable_root_str.as_str()))
        .expect("writable root should be rebound writable");

    assert!(
        writable_root_bind_index < blocked_mask_index,
        "expected unreadable carveout to be re-applied after writable bind: {:#?}",
        args.args
    );
}

#[test]
fn split_policy_reenables_nested_writable_subpaths_after_read_only_parent() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writable_root = temp_dir.path().join("workspace");
    let docs = writable_root.join("docs");
    let docs_public = docs.join("public");
    std::fs::create_dir_all(&docs_public).expect("create docs/public");
    let writable_root =
        AbsolutePathBuf::from_absolute_path(&writable_root).expect("absolute writable root");
    let docs = AbsolutePathBuf::from_absolute_path(&docs).expect("absolute docs");
    let docs_public =
        AbsolutePathBuf::from_absolute_path(&docs_public).expect("absolute docs/public");
    let mut entries = vec![
        FileSystemSandboxEntry::new(writable_root.into(), FileSystemAccessMode::Write),
        FileSystemSandboxEntry::new(docs.clone().into(), FileSystemAccessMode::Read),
        FileSystemSandboxEntry::new(docs_public.clone().into(), FileSystemAccessMode::Write),
    ];
    for name in [".git", ".agents", ".codex", ".aws"] {
        entries.push(FileSystemSandboxEntry::skip_missing_path(
            docs_public.join(name).into(),
            FileSystemAccessMode::Read,
        ));
    }
    let policy = FileSystemSandboxPolicy::restricted(entries);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let docs_str = path_to_string(docs.as_path());
    let docs_public_str = path_to_string(docs_public.as_path());
    let docs_ro_index = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--ro-bind-fd", docs_str.as_str()))
        .expect("docs should be remounted read-only");
    let docs_public_rw_index = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--bind-fd", docs_public_str.as_str()))
        .expect("docs/public should be rebound writable");

    assert!(
        docs_ro_index < docs_public_rw_index,
        "expected read-only parent remount before nested writable bind: {:#?}",
        args.args
    );
    for name in [".git", ".agents", ".codex", ".aws"] {
        let metadata_path = path_to_string(docs_public.join(name).as_path());
        let mount_indices = args
            .args
            .windows(2)
            .enumerate()
            .filter_map(|(index, window)| {
                (window == ["--tmpfs", metadata_path.as_str()]).then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(mount_indices.len(), 1, "one mount for {metadata_path}");
        assert!(
            docs_public_rw_index < mount_indices[0],
            "metadata must be mounted after its writable root: {:#?}",
            args.args
        );
    }
}

#[test]
fn split_policy_reenables_writable_subpaths_after_unreadable_parent() {
    let temp_dir = TempDir::new().expect("temp dir");
    let blocked = temp_dir.path().join("blocked");
    let allowed = blocked.join("allowed");
    std::fs::create_dir_all(&allowed).expect("create blocked/allowed");
    let blocked = AbsolutePathBuf::from_absolute_path(&blocked).expect("absolute blocked");
    let allowed = AbsolutePathBuf::from_absolute_path(&allowed).expect("absolute allowed");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked.clone().into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: allowed.clone().into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let blocked_str = path_to_string(blocked.as_path());
    let allowed_str = path_to_string(allowed.as_path());
    let blocked_none_index = args
        .args
        .windows(4)
        .position(|window| window == ["--perms", "111", "--tmpfs", blocked_str.as_str()])
        .expect("blocked should be masked first");
    let allowed_dir_index = args
        .args
        .windows(2)
        .position(|window| window == ["--dir", allowed_str.as_str()])
        .expect("allowed mount target should be recreated");
    let blocked_remount_ro_index = args
        .args
        .windows(2)
        .position(|window| window == ["--remount-ro", blocked_str.as_str()])
        .expect("blocked directory should be remounted read-only");
    let allowed_bind_index = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--bind-fd", allowed_str.as_str()))
        .expect("allowed path should be rebound writable");

    assert!(
        blocked_none_index < allowed_dir_index
            && allowed_dir_index < blocked_remount_ro_index
            && blocked_remount_ro_index < allowed_bind_index,
        "expected writable child target recreation before remounting and rebinding under unreadable parent: {:#?}",
        args.args
    );
}

#[test]
fn split_policy_reenables_writable_files_after_unreadable_parent() {
    let temp_dir = TempDir::new().expect("temp dir");
    let blocked = temp_dir.path().join("blocked");
    let allowed_dir = blocked.join("allowed");
    let allowed_file = allowed_dir.join("note.txt");
    std::fs::create_dir_all(&allowed_dir).expect("create blocked/allowed");
    std::fs::write(&allowed_file, "ok").expect("create note");
    let blocked = AbsolutePathBuf::from_absolute_path(&blocked).expect("absolute blocked");
    let allowed_dir =
        AbsolutePathBuf::from_absolute_path(&allowed_dir).expect("absolute allowed dir");
    let allowed_file =
        AbsolutePathBuf::from_absolute_path(&allowed_file).expect("absolute allowed file");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked.clone().into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: allowed_file.clone().into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let blocked_str = path_to_string(blocked.as_path());
    let allowed_dir_str = path_to_string(allowed_dir.as_path());
    let allowed_file_str = path_to_string(allowed_file.as_path());

    assert!(
        args.args
            .windows(2)
            .any(|window| window == ["--dir", allowed_dir_str.as_str()]),
        "expected ancestor directory to be recreated: {:#?}",
        args.args
    );
    assert!(
        !args
            .args
            .windows(2)
            .any(|window| window == ["--dir", allowed_file_str.as_str()]),
        "writable file target should not be converted into a directory: {:#?}",
        args.args
    );
    let blocked_none_index = args
        .args
        .windows(4)
        .position(|window| window == ["--perms", "111", "--tmpfs", blocked_str.as_str()])
        .expect("blocked should be masked first");
    let allowed_bind_index = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--bind-fd", allowed_file_str.as_str()))
        .expect("allowed file should be rebound writable");

    assert!(
        blocked_none_index < allowed_bind_index,
        "expected unreadable parent mask before rebinding writable file child: {:#?}",
        args.args
    );
}

#[test]
fn split_policy_reenables_nested_writable_roots_after_unreadable_parent() {
    let temp_dir = TempDir::new().expect("temp dir");
    let writable_root = temp_dir.path().join("workspace");
    let blocked = writable_root.join("blocked");
    let allowed = blocked.join("allowed");
    std::fs::create_dir_all(&allowed).expect("create blocked/allowed dir");
    let writable_root =
        AbsolutePathBuf::from_absolute_path(&writable_root).expect("absolute writable root");
    let blocked = AbsolutePathBuf::from_absolute_path(&blocked).expect("absolute blocked dir");
    let allowed = AbsolutePathBuf::from_absolute_path(&allowed).expect("absolute allowed dir");
    let blocked_str = path_to_string(blocked.as_path());
    let allowed_str = path_to_string(allowed.as_path());
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: writable_root.into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked.into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: allowed.into(),
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let blocked_none_index = args
        .args
        .windows(4)
        .position(|window| window == ["--perms", "111", "--tmpfs", blocked_str.as_str()])
        .expect("blocked should be masked first");
    let allowed_dir_index = args
        .args
        .windows(2)
        .position(|window| window == ["--dir", allowed_str.as_str()])
        .expect("allowed mount target should be recreated");
    let allowed_bind_index = args
        .args
        .windows(3)
        .position(|window| is_pinned_bind(window, "--bind-fd", allowed_str.as_str()))
        .expect("allowed path should be rebound writable");

    assert!(
        blocked_none_index < allowed_dir_index && allowed_dir_index < allowed_bind_index,
        "expected unreadable parent mask before recreating and rebinding writable child: {:#?}",
        args.args
    );
}

#[test]
fn split_policy_masks_root_read_directory_carveouts() {
    let temp_dir = TempDir::new().expect("temp dir");
    let blocked = temp_dir.path().join("blocked");
    std::fs::create_dir_all(&blocked).expect("create blocked dir");
    let blocked = AbsolutePathBuf::from_absolute_path(&blocked).expect("absolute blocked dir");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked.clone().into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    let blocked_str = path_to_string(blocked.as_path());

    assert!(
        args.args
            .windows(3)
            .any(|window| window == ["--ro-bind", "/", "/"])
    );
    assert!(
        args.args
            .windows(4)
            .any(|window| { window == ["--perms", "000", "--tmpfs", blocked_str.as_str()] })
    );
    assert!(
        args.args
            .windows(2)
            .any(|window| window == ["--remount-ro", blocked_str.as_str()])
    );
}

#[test]
fn denial_uses_the_bound_directory_after_a_host_rename() {
    let temp = TempDir::new().unwrap();
    let outer = temp.path().join("outer");
    let root = outer.join("data");
    let secret = root.join("private");
    fs::create_dir_all(&root).unwrap();
    fs::write(&secret, "secret").unwrap();
    let mut mounts = MountSources::default();
    let source = mounts.pin(&root).unwrap();
    let policy = FileSystemSandboxPolicy::read_only();
    let options = BwrapOptions::default();
    let mut plan = super::create_filesystem_args(&policy, &root, options).unwrap();
    let bind = Op::Write(Source::Fd(Arc::clone(&source.file))).at(&root);
    // Reopening this subtree must supersede an earlier empty mask.
    mounts.mask_empty(
        &mut plan,
        SyntheticMountTarget::missing_empty_directory(&root),
    );
    mounts.bind(&mut plan.mounts, bind).unwrap();
    fs::rename(&outer, temp.path().join("original")).unwrap();
    let pin = &mounts.grants[&root];
    verify_pin(&root, pin.file.as_ref(), rustix::fs::CWD, &root)
        .expect_err("a root still absent at handoff must stop launch");
    let mut protect = || {
        append_read_only_subpath_args(
            &mut plan,
            &mut mounts,
            &secret,
            std::slice::from_ref(&root),
            &BTreeSet::new(),
        )
    };
    assert!(protect().is_err());
    fs::create_dir_all(&root).unwrap();
    fs::write(&secret, "replacement").unwrap();
    assert!(protect().is_err());
    fs::remove_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(temp.path(), &root).unwrap();
    mask_denial(&mut mounts, &mut plan, &secret, &[]).unwrap();
    let mask = plan.mounts.last().unwrap();
    assert!(mask.dest == secret && matches!(mask.op, Op::FileMask));
}

#[test]
fn split_policy_masks_root_read_file_carveouts() {
    let temp_dir = TempDir::new().expect("temp dir");
    let blocked_file = temp_dir.path().join("blocked.txt");
    let second_blocked_file = temp_dir.path().join("second-blocked.txt");
    std::fs::write(&blocked_file, "secret").expect("create blocked file");
    std::fs::write(&second_blocked_file, "dummy secret").expect("create second blocked file");
    let blocked_file =
        AbsolutePathBuf::from_absolute_path(&blocked_file).expect("absolute blocked file");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: blocked_file.clone().into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: AbsolutePathBuf::from_absolute_path(&second_blocked_file)
                .expect("absolute second blocked file")
                .into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_filesystem_args(&policy, temp_dir.path(), BwrapOptions::default())
        .expect("filesystem args");
    assert_preserved_mount_fds(&args, /*data_mounts*/ 2);
    assert!(args.synthetic_mount_targets.is_empty());
    for blocked_file in [blocked_file.as_path(), second_blocked_file.as_path()] {
        assert!(args.args.windows(5).any(|window| {
            window[0] == "--perms"
                && window[1] == "000"
                && window[2] == "--ro-bind-data"
                && window[4] == path_to_string(blocked_file)
        }));
    }
}

fn bind_count(plan: &BwrapArgs, destination: &str) -> usize {
    plan.args
        .windows(3)
        .filter(|a| {
            a[2] == destination
                && matches!(
                    a[0].as_str(),
                    "--bind" | "--bind-fd" | "--ro-bind" | "--ro-bind-fd"
                )
        })
        .count()
}

fn has_bind(plan: &BwrapArgs, flag: &str, destination: &str) -> bool {
    plan.args
        .windows(3)
        .any(|args| is_pinned_bind(args, flag, destination))
}

fn is_pinned_bind(args: &[String], flag: &str, destination: &str) -> bool {
    args[0] == flag && args[2] == destination && {
        let source =
            fs::read_link(format!("/proc/self/fd/{}", args[1])).expect("live mount source");
        source == fs::canonicalize(destination).expect("physical destination")
    }
}

fn assert_preserved_mount_fds(args: &BwrapArgs, data_mounts: usize) {
    let data = args.args.iter().filter(|arg| *arg == "--ro-bind-data");
    assert_eq!(data.count(), data_mounts);
    let mount_fds = args
        .args
        .windows(3)
        .filter(|window| window[0] == "--ro-bind-data" || window[0].ends_with("bind-fd"))
        .map(|window| window[1].parse::<i32>().expect("mount fd"))
        .collect::<Vec<_>>();
    let distinct_fds = mount_fds.iter().copied().collect::<HashSet<_>>();
    assert_eq!(mount_fds.len(), distinct_fds.len());
    assert_eq!(
        distinct_fds,
        args.preserved_files
            .iter()
            .map(AsRawFd::as_raw_fd)
            .collect()
    );
}

#[test]
fn helper_rejects_plans_with_synthetic_metadata_targets() -> Result<()> {
    let temp = TempDir::new()?;
    let workspace = temp.path();
    let secret = workspace.join("secret");
    std::fs::write(&secret, b"secret")?;
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(workspace)?.into(),
            FileSystemAccessMode::Write,
        ),
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(&secret)?.into(),
            FileSystemAccessMode::Deny,
        ),
    ]);
    let plan = create_filesystem_plan(
        &policy,
        workspace,
        BwrapOptions::default(),
        MountPlanning::Launch,
    )?;
    assert!(!plan.args.synthetic_mount_targets.is_empty());
    assert!(plan.args.preserved_files.is_empty());
    assert!(crate::helper_mounts::MountSnapshot::from_plan(&plan.args, plan.masks).is_none());
    let launch = plan.args.render(/*native_fd_binds*/ true)?;
    assert_file_masked(&launch.args, &secret);
    Ok(())
}

#[test]
fn helper_launch_rechecks_masked_file_parent_identity() -> Result<()> {
    let directory = TempDir::new()?;
    let cwd = directory.path();
    let parent = cwd.join("config");
    let incoming = cwd.join("incoming");
    std::fs::create_dir(&parent)?;
    std::fs::create_dir(&incoming)?;
    let secret = parent.join("secret");
    std::fs::write(&secret, "private")?;
    std::fs::hard_link(&secret, incoming.join("secret"))?;
    let mut policy = FileSystemSandboxPolicy::read_only();
    policy.entries.push(FileSystemSandboxEntry::new(
        AbsolutePathBuf::from_absolute_path(&secret)?.into(),
        FileSystemAccessMode::Deny,
    ));
    let plan = create_filesystem_plan(&policy, cwd, BwrapOptions::default(), RECHECK)?;
    let expected = crate::helper_mounts::MountSnapshot::from_plan(&plan.args, plan.masks)
        .expect("stable plan")
        .digest()
        .expect("digest");
    let options = BwrapOptions {
        expected_helper_mounts: Some(&expected),
        ..Default::default()
    };

    // Creating an unrelated sibling changes the directory's ctime but not its identity.
    std::fs::write(parent.join("other"), "unrelated")?;
    create_filesystem_args(&policy, cwd, options)?;
    // Both names already refer to the same inode. Only the parent changes.
    std::fs::rename(&parent, cwd.join("old"))?;
    std::fs::rename(incoming, parent)?;
    let error = create_filesystem_args(&policy, cwd, options).expect_err("stale file mask");
    assert!(error.to_string().contains("mounts changed"), "{error}");
    Ok(())
}

#[test]
fn helper_launch_rechecks_globs_and_root_identity_before_mounting() -> Result<()> {
    let directory = TempDir::new()?;
    let cwd = directory.path();
    let root = cwd.join("readable");
    std::fs::create_dir(&root)?;
    let policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(&root)?.into(),
            FileSystemAccessMode::Read,
        ),
        unreadable_glob_entry(format!("{}/*.env", root.display())),
    ]);
    let plan = create_filesystem_plan(&policy, cwd, BwrapOptions::default(), RECHECK)?;
    let expected = crate::helper_mounts::MountSnapshot::from_plan(&plan.args, plan.masks)
        .expect("stable plan")
        .digest()
        .expect("digest");
    let options = BwrapOptions {
        expected_helper_mounts: Some(&expected),
        ..Default::default()
    };
    create_filesystem_args(&policy, cwd, options)?;
    let secret = root.join("new.env");
    std::fs::write(&secret, b"secret")?;
    let error = create_filesystem_args(&policy, cwd, options).expect_err("new glob match");
    assert!(error.to_string().contains("mounts changed"), "{error}");
    std::fs::remove_file(secret)?;
    create_filesystem_args(&policy, cwd, options)?;

    std::fs::rename(&root, cwd.join("original"))?;
    std::fs::create_dir(&root)?;
    let error = create_filesystem_args(&policy, cwd, options).expect_err("stale mount plan");
    assert!(error.to_string().contains("mounts changed"), "{error}");
    Ok(())
}

const RECHECK: MountPlanning<'static> = MountPlanning::Reuse {
    previous: None,
    cancelled: &|| false,
};

#[test]
fn cancelled_helper_scan_stops_even_without_matches() -> Result<()> {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let root = tempfile::tempdir()?;
    for i in 0..16 {
        fs::write(root.path().join(format!("file-{i}")), "")?;
    }
    let polls = AtomicUsize::new(0);
    let cancelled = || polls.fetch_add(1, Ordering::Relaxed) >= 4;
    let result = expand_globs(
        &[format!("{}/**/*.env", root.path().display())],
        root.path(),
        /*max_depth*/ None,
        MountPlanning::Reuse {
            previous: None,
            cancelled: &cancelled,
        },
    );
    let error = result.expect_err("cancellation must not return a partial scan");
    assert!(
        matches!(error.details(), codex_protocol::error::CodexErrorDetails::Io(err) if err.kind() == io::ErrorKind::Interrupted)
    );
    Ok(())
}

#[test]
fn unreadable_globs_expand_existing_matches_with_configured_depth() {
    let temp_dir = TempDir::new().expect("temp dir");
    let root_env = temp_dir.path().join(".env");
    let nested_env = temp_dir.path().join("app").join(".env");
    let too_deep_env = temp_dir.path().join("app").join("deep").join(".env");
    let literal_env = temp_dir.path().join("[literal.env");
    std::fs::create_dir_all(too_deep_env.parent().expect("parent")).expect("create parent");
    std::fs::write(temp_dir.path().join(".gitignore"), ".env\n").expect("write gitignore");
    std::fs::write(&root_env, "secret").expect("write root env");
    std::fs::write(&nested_env, "secret").expect("write nested env");
    std::fs::write(&too_deep_env, "secret").expect("write deep env");
    std::fs::write(&literal_env, "secret").expect("write literal class env");
    let policy =
        default_policy_with_unreadable_glob(format!("{}/**/*.env", temp_dir.path().display()));

    let args = create_filesystem_args(
        &policy,
        temp_dir.path(),
        BwrapOptions {
            glob_scan_max_depth: Some(2),
            ..Default::default()
        },
    )
    .expect("filesystem args");

    assert_file_masked(&args.args, &root_env);
    assert_file_masked(&args.args, &nested_env);
    assert!(
        !args
            .args
            .iter()
            .any(|arg| arg == &path_to_string(&too_deep_env)),
        "max depth should keep deeper matches out of bwrap args: {:#?}",
        args.args
    );
    for (glob, expected) in [
        ("*.env", vec![root_env.clone(), literal_env.clone()]),
        (
            "**/*.env",
            vec![root_env, literal_env.clone(), nested_env.clone()],
        ),
        ("app*/.env", vec![nested_env]),
        ("[*.env", vec![literal_env.clone()]),
        (r"\[*.env", vec![literal_env]),
    ] {
        assert_eq!(
            expand_unreadable_globs(
                &[format!("{}/{glob}", temp_dir.path().display())],
                temp_dir.path(),
                /*max_depth*/ Some(2),
            )
            .expect("expand scanner glob"),
            expected
                .into_iter()
                .map(|path| AbsolutePathBuf::from_absolute_path_checked(path)
                    .expect("absolute path"))
                .collect::<Vec<_>>(),
        );
    }
}

#[cfg(unix)]
#[test]
fn unreadable_globs_add_canonical_targets_for_symlink_matches() {
    let temp_dir = TempDir::new().expect("temp dir");
    let real_root = temp_dir.path().join("real");
    let link_root = temp_dir.path().join("link");
    let real_secret = real_root.join("secret.env");
    std::fs::create_dir_all(&real_root).expect("create real root");
    std::fs::write(&real_secret, "secret").expect("write real secret");
    std::os::unix::fs::symlink(&real_root, &link_root).expect("create symlink");
    let policy = default_policy_with_unreadable_glob(format!("{}/**/*.env", link_root.display()));

    let args = create_filesystem_args(
        &policy,
        temp_dir.path(),
        BwrapOptions {
            glob_scan_max_depth: Some(2),
            ..Default::default()
        },
    )
    .expect("filesystem args");

    assert_file_masked(&args.args, &real_secret);
}

#[test]
fn unreadable_glob_root_metadata_errors_fail_before_scanning() {
    let temp_dir = TempDir::new().expect("temp dir");
    let root = temp_dir.path().join("loop");
    std::os::unix::fs::symlink(&root, &root).expect("create symlink loop");
    let error = expand_unreadable_globs(
        &[format!("{}/**/.env", root.display())],
        temp_dir.path(),
        /*max_depth*/ None,
    )
    .expect_err("metadata errors must reject deny-glob expansion")
    .to_string();

    assert!(error.contains(&root.display().to_string()));
    assert!(error.contains(&io::Error::from_raw_os_error(libc::ELOOP).to_string()));
}

#[test]
fn unreadable_glob_traversal_errors_fail_closed() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping permission fixture as root");
        return;
    }
    let temp = TempDir::new().expect("temp dir");
    let denied = temp.path().join("denied");
    fs::create_dir(&denied).expect("create denied directory");
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o0)).expect("deny traversal");
    // Keep the denied directory within the scan depth: ignore versions differ
    // on whether parallel walks report errors at the depth boundary.
    let results =
        [("*.env", None), ("**/*.env", None), ("**/*.env", Some(2))].map(|(glob, max_depth)| {
            [MountPlanning::Launch, RECHECK].map(|scan| {
                expand_globs(
                    &[format!("{}/{glob}", temp.path().display())],
                    temp.path(),
                    max_depth,
                    scan,
                )
            })
        });
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).expect("restore traversal");
    for result in results.into_iter().flatten() {
        let error = result.expect_err("incomplete scans must fail").to_string();
        assert!(error.contains(&denied.display().to_string()));
        assert!(error.contains(&io::Error::from_raw_os_error(libc::EACCES).to_string()));
    }
}

#[test]
fn unreadable_globs_skip_absent_and_non_directory_roots() {
    let temp_dir = TempDir::new().expect("temp dir");
    let missing = temp_dir.path().join("missing");
    let file = temp_dir.path().join("file");
    fs::write(&file, "ordinary file").expect("write file");

    for root in [missing, file.join("child"), file] {
        let paths = expand_unreadable_globs(
            &[format!("{}/**/.env", root.display())],
            temp_dir.path(),
            /*max_depth*/ None,
        )
        .expect("roots without possible matches should be skipped");

        assert_eq!(paths, Vec::<AbsolutePathBuf>::new());
    }
}

#[test]
fn unreadable_globs_follow_symlink_roots() {
    let temp_dir = TempDir::new().expect("temp dir");
    let root = temp_dir.path().join("data");
    fs::create_dir(&root).expect("create directory");
    let secret = root.join(".env");
    fs::write(&secret, "secret").expect("write secret");
    let link = temp_dir.path().join("link");
    std::os::unix::fs::symlink(&root, &link).expect("create directory symlink");

    std::os::unix::fs::symlink(&root, root.join("cycle")).expect("child directory link");
    let outside = temp_dir.path().join("outside.txt");
    fs::write(&outside, "public").expect("outside file");
    std::os::unix::fs::symlink(outside, root.join("alias.env")).expect("matching child symlink");
    let expected = [secret, link.join(".env")]
        .into_iter()
        .map(|path| AbsolutePathBuf::from_absolute_path_checked(path).expect("absolute path"))
        .collect::<Vec<_>>();

    for glob in ["*.env", "**/*.env"] {
        for scan in [MountPlanning::Launch, RECHECK] {
            let paths = expand_globs(
                &[format!("{}/{glob}", link.display())],
                temp_dir.path(),
                /*max_depth*/ None,
                scan,
            )
            .expect("expand deny glob");
            assert_eq!(paths, expected);
        }
    }
}

#[test]
fn root_prefix_unreadable_globs_fail_closed_on_linux() {
    let policy = default_policy_with_unreadable_glob("/**/*.env".to_string());
    let error = create_bwrap_command_args(
        vec!["/bin/true".to_string()],
        &policy,
        Path::new("/tmp"),
        Path::new("/tmp"),
        BwrapOptions::default(),
    )
    .expect_err("root-prefix deny-read glob must reject sandbox construction");

    assert_eq!(
        error.to_string(),
        "Fatal error: unreadable glob `/**/*.env` cannot be safely expanded; use a pattern with a non-root directory prefix"
    );
}

/// Assert that `path` is masked due to a bwrap arg sequence like:
///
/// `bwrap ... --perms 000 --ro-bind-data FD PATH`
fn assert_file_masked(args: &[String], path: &Path) {
    let path = path_to_string(path);
    assert!(
        args.windows(5).any(|window| {
            window[0] == "--perms"
                && window[1] == "000"
                && window[2] == "--ro-bind-data"
                && window[4] == path
        }),
        "expected file mask for {path}: {args:#?}"
    );
}

/// Assert that `path` is backed by an fd-supplied empty file without
/// changing the next mount operation's permissions.
fn assert_empty_file_bound_without_perms(args: &[String], path: &Path) {
    let path = path_to_string(path);
    assert!(
        args.windows(3)
            .any(|window| { window[0] == "--ro-bind-data" && window[2] == path }),
        "expected empty file bind for {path}: {args:#?}"
    );
    assert!(
        !args.windows(5).any(|window| {
            window[0] == "--perms"
                && window[1] == "000"
                && window[2] == "--ro-bind-data"
                && window[4] == path
        }),
        "missing path bind should not set explicit file perms for {path}: {args:#?}"
    );
}

fn assert_empty_directory_mounted_read_only(args: &[String], path: &Path) {
    let path = path_to_string(path);
    assert!(
        args.windows(4)
            .any(|window| window == ["--perms", "555", "--tmpfs", path.as_str()]),
        "expected empty directory mount for {path}: {args:#?}"
    );
    assert!(
        args.windows(2)
            .any(|window| window == ["--remount-ro", path.as_str()]),
        "expected read-only remount for {path}: {args:#?}"
    );
}

fn synthetic_mount_target_paths(args: &BwrapArgs) -> Vec<PathBuf> {
    args.synthetic_mount_targets
        .iter()
        .map(|target| target.path().to_path_buf())
        .collect()
}
