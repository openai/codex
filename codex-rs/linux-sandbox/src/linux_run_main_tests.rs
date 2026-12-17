#[cfg(test)]
use super::*;
#[cfg(test)]
use crate::linux_run_main::install_bwrap_signal_forwarders;
#[cfg(test)]
use crate::linux_run_main::wait_for_child;
#[cfg(test)]
use codex_network_proxy::ManagedNetworkSandboxContext;
#[cfg(test)]
use codex_protocol::models::PermissionProfile;
#[cfg(test)]
use codex_protocol::protocol::FileSystemSandboxPolicy;
#[cfg(test)]
use codex_protocol::protocol::NetworkSandboxPolicy;
#[cfg(test)]
use codex_utils_absolute_path::AbsolutePathBuf;
#[cfg(test)]
use pretty_assertions::assert_eq;

fn read_only_permission_profile() -> PermissionProfile {
    PermissionProfile::read_only()
}

fn read_only_file_system_policy() -> FileSystemSandboxPolicy {
    read_only_permission_profile().file_system_sandbox_policy()
}

#[test]
fn reports_install_path_changes_only_for_fd_exec_with_system_bwrap() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let installed = dir.path().join("codex");
    let system_fd_route = || inner_route_marker(Some(&installed), /*system_bwrap*/ true);
    std::os::unix::fs::symlink("/proc/self/exe", &installed)?;
    assert_eq!(system_fd_route(), b'F');
    fs::remove_file(&installed)?;
    assert_eq!(system_fd_route(), b'R');
    fs::write(&installed, b"replacement")?;
    assert_eq!(system_fd_route(), b'R');
    assert_eq!(
        inner_route_marker(Some(&installed), /*system_bwrap*/ false),
        b'F'
    );
    assert_eq!(
        inner_route_marker(/*fd_install_path*/ None, /*system_bwrap*/ true),
        b'P'
    );
    Ok(())
}

#[test_case::test_case("/newroot/proc"; "older bubblewrap")]
#[test_case::test_case("/proc"; "bubblewrap 0.12")]
fn detects_proc_mount_failures(destination: &str) {
    for error in [
        "Invalid argument",
        "Operation not permitted",
        "Permission denied",
    ] {
        let stderr = format!("bwrap: Can't mount proc on {destination}: {error}\n");
        assert!(is_proc_mount_failure(&stderr), "{stderr}");
    }
}

#[test_case::test_case("bwrap: Can't bind mount /dev/null: Operation not permitted"; "non proc mount")]
#[test_case::test_case("bwrap: Can't mount proc on /proc-other: Operation not permitted"; "different destination")]
#[test_case::test_case("bwrap: Can't mount proc on /proc: Limit exceeded (ENOSPC)"; "unhandled mount error")]
#[test_case::test_case("bwrap: Can't mount proc on /newroot/proc: Limit exceeded (ENOSPC)\nbwrap: Permission denied"; "unrelated error on a different line")]
fn ignores_unrelated_mount_errors(stderr: &str) {
    assert!(!is_proc_mount_failure(stderr), "{stderr}");
}

#[test]
fn inserts_bwrap_argv0_before_command_separator() {
    let file_system_sandbox_policy = read_only_file_system_policy();
    let mut argv = build_bwrap_argv(
        vec!["/bin/true".to_string()],
        &file_system_sandbox_policy,
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: true,
            network_mode: BwrapNetworkMode::FullAccess,
            ..Default::default()
        },
    )
    .expect("build bwrap argv")
    .args;
    apply_inner_command_argv0_for_launcher(
        &mut argv,
        /*supports_argv0*/ true,
        "/tmp/codex-arg0-session/codex-linux-sandbox".to_string(),
    );
    let separator = argv.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(
        &argv[separator - 2..],
        ["--argv0", "codex-linux-sandbox", "--", "/bin/true"]
    );
}

#[test]
fn rewrites_inner_command_path_when_bwrap_lacks_argv0() {
    let file_system_sandbox_policy = read_only_file_system_policy();
    let mut argv = build_bwrap_argv(
        vec!["/bin/true".to_string()],
        &file_system_sandbox_policy,
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: true,
            network_mode: BwrapNetworkMode::FullAccess,
            ..Default::default()
        },
    )
    .expect("build bwrap argv")
    .args;
    apply_inner_command_argv0_for_launcher(
        &mut argv,
        /*supports_argv0*/ false,
        "/tmp/codex-arg0-session/codex-linux-sandbox".to_string(),
    );

    assert!(!argv.iter().any(|arg| arg == "--argv0"));
    assert!(
        argv.windows(2)
            .any(|window| { window == ["--", "/tmp/codex-arg0-session/codex-linux-sandbox"] })
    );
}

#[test]
fn rewrites_bwrap_helper_command_not_nested_user_command_when_current_exe_appears_later() {
    let nested_current_exe = std::env::current_exe()
        .expect("current exe")
        .to_string_lossy()
        .into_owned();
    let mut argv = vec![
        "bwrap".to_string(),
        "--".to_string(),
        "/tmp/helper-symlink".to_string(),
        "--sandbox-policy-cwd".to_string(),
        "/tmp/cwd".to_string(),
        "--".to_string(),
        nested_current_exe.clone(),
        "--codex-run-as-apply-patch".to_string(),
        "patch".to_string(),
    ];

    apply_inner_command_argv0_for_launcher(
        &mut argv,
        /*supports_argv0*/ false,
        "/tmp/argv0-fallback-helper".to_string(),
    );

    assert_eq!(
        argv,
        vec![
            "bwrap".to_string(),
            "--".to_string(),
            "/tmp/argv0-fallback-helper".to_string(),
            "--sandbox-policy-cwd".to_string(),
            "/tmp/cwd".to_string(),
            "--".to_string(),
            nested_current_exe,
            "--codex-run-as-apply-patch".to_string(),
            "patch".to_string(),
        ]
    );
}

#[test]
fn inserts_unshare_net_when_network_isolation_requested() {
    let file_system_sandbox_policy = read_only_file_system_policy();
    let argv = build_bwrap_argv(
        vec!["/bin/true".to_string()],
        &file_system_sandbox_policy,
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: true,
            network_mode: BwrapNetworkMode::Isolated,
            ..Default::default()
        },
    )
    .expect("build bwrap argv")
    .args;
    assert!(argv.contains(&"--unshare-net".to_string()));
}

#[test]
fn inserts_unshare_net_when_proxy_only_network_mode_requested() {
    let file_system_sandbox_policy = read_only_file_system_policy();
    let argv = build_bwrap_argv(
        vec!["/bin/true".to_string()],
        &file_system_sandbox_policy,
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: true,
            network_mode: BwrapNetworkMode::ProxyOnly,
            ..Default::default()
        },
    )
    .expect("build bwrap argv")
    .args;
    assert!(argv.contains(&"--unshare-net".to_string()));
}

#[test]
fn masks_wsl_interop_with_full_network_and_restricted_filesystem() {
    let argv = build_bwrap_argv(
        vec!["/bin/true".to_string()],
        &read_only_file_system_policy(),
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            network_mode: BwrapNetworkMode::FullAccess,
            mask_wsl_interop: true,
            ..Default::default()
        },
    )
    .expect("build bwrap argv")
    .render(/*native_fd_binds*/ true)
    .unwrap()
    .args;

    assert!(argv.windows(2).any(|args| args == ["--tmpfs", "/run/WSL"]));
    assert!(!argv.iter().any(|arg| arg == "--unshare-net"));
}

#[test]
fn masks_inherited_procfs_when_wsl_interop_is_masked_without_fresh_proc() {
    let argv = build_bwrap_argv(
        vec!["/bin/true".to_string()],
        &read_only_file_system_policy(),
        Path::new("/"),
        Path::new("/"),
        BwrapOptions {
            mount_proc: false,
            network_mode: BwrapNetworkMode::FullAccess,
            mask_wsl_interop: true,
            ..Default::default()
        },
    )
    .expect("build bwrap argv")
    .render(/*native_fd_binds*/ true)
    .unwrap()
    .args;

    assert!(argv.windows(2).any(|args| args == ["--tmpfs", "/run/WSL"]));
    assert!(argv.windows(2).any(|args| args == ["--tmpfs", "/proc"]));
    assert!(!argv.windows(2).any(|args| args == ["--proc", "/proc"]));
}

#[test]
fn proxy_only_mode_takes_precedence_over_full_network_policy() {
    let mode = bwrap_network_mode(
        NetworkSandboxPolicy::Enabled,
        /*allow_network_for_proxy*/ true,
    );
    assert_eq!(mode, BwrapNetworkMode::ProxyOnly);
}

#[test]
fn split_only_filesystem_policy_requires_direct_runtime_enforcement() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    let docs = temp_dir.path().join("docs");
    std::fs::create_dir_all(&docs).expect("create docs");
    let docs = AbsolutePathBuf::from_absolute_path(&docs).expect("absolute docs");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        codex_protocol::permissions::FileSystemSandboxEntry {
            path: codex_protocol::permissions::FileSystemPath::Special {
                value: codex_protocol::permissions::FileSystemSpecialPath::project_roots(
                    /*subpath*/ None,
                ),
            },
            access: codex_protocol::permissions::FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        codex_protocol::permissions::FileSystemSandboxEntry {
            path: docs.into(),
            access: codex_protocol::permissions::FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
    ]);

    assert!(
        policy.needs_direct_runtime_enforcement(NetworkSandboxPolicy::Restricted, temp_dir.path(),)
    );
}

#[test]
fn root_write_read_only_carveout_requires_direct_runtime_enforcement() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    let docs = temp_dir.path().join("docs");
    std::fs::create_dir_all(&docs).expect("create docs");
    let docs = AbsolutePathBuf::from_absolute_path(&docs).expect("absolute docs");
    let policy = FileSystemSandboxPolicy::restricted(vec![
        codex_protocol::permissions::FileSystemSandboxEntry {
            path: codex_protocol::permissions::FileSystemPath::Special {
                value: codex_protocol::permissions::FileSystemSpecialPath::Root,
            },
            access: codex_protocol::permissions::FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        codex_protocol::permissions::FileSystemSandboxEntry {
            path: docs.into(),
            access: codex_protocol::permissions::FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
    ]);

    assert!(
        policy.needs_direct_runtime_enforcement(NetworkSandboxPolicy::Restricted, temp_dir.path(),)
    );
}

#[test]
fn managed_proxy_preflight_argv_unshares_network() {
    let mode = bwrap_network_mode(
        NetworkSandboxPolicy::Enabled,
        /*allow_network_for_proxy*/ true,
    );
    let argv = build_preflight_bwrap_argv(BwrapOptions {
        network_mode: mode,
        ..Default::default()
    })
    .expect("build preflight argv")
    .args;
    assert!(argv.iter().any(|arg| arg == "--"));
    assert!(argv.iter().any(|arg| arg == "--unshare-net"));
}

#[test]
fn proc_mount_preflight_does_not_bind_the_full_filesystem() {
    let argv = build_preflight_bwrap_argv(BwrapOptions::default())
        .expect("build preflight argv")
        .render(/*native_fd_binds*/ true)
        .unwrap()
        .args;

    assert!(argv.windows(2).any(|window| window == ["--tmpfs", "/"]));
    assert!(argv.windows(2).any(|window| window == ["--proc", "/proc"]));
    assert!(
        !argv
            .windows(3)
            .any(|window| window == ["--ro-bind", "/", "/"])
    );
    assert!(!argv.windows(3).any(|window| window == ["--bind", "/", "/"]));
}

#[test]
fn proc_mount_preflight_preserves_wsl_masks() {
    let argv = build_preflight_bwrap_argv(BwrapOptions {
        mask_wsl_interop: true,
        mask_wslg_distro: true,
        ..Default::default()
    })
    .expect("build WSL preflight argv")
    .render(/*native_fd_binds*/ true)
    .unwrap()
    .args;

    assert!(argv.windows(2).any(|window| window == ["--proc", "/proc"]));
    assert!(
        argv.windows(2)
            .any(|window| window == ["--tmpfs", WSL_INTEROP_DIR])
    );
    assert!(argv.windows(6).any(|window| {
        window
            == [
                "--perms",
                "000",
                "--tmpfs",
                WSLG_DISTRO_ROOT,
                "--remount-ro",
                WSLG_DISTRO_ROOT,
            ]
    }));
}

fn register_synthetic_mount_targets(
    targets: &[SyntheticMountTarget],
) -> io::Result<Vec<SyntheticMountTargetRegistration>> {
    let _lock = lock_registry()?;
    register_mounts(targets, &[])
}

#[test]
fn cleanup_synthetic_mount_targets_removes_only_empty_mount_targets() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    let empty_file = temp_dir.path().join(".git");
    let empty_dir = temp_dir.path().join(".agents");
    let non_empty_file = temp_dir.path().join("non-empty");
    let missing_file = temp_dir.path().join(".missing");
    let registrations = register_synthetic_mount_targets(&[
        crate::bwrap::SyntheticMountTarget::missing(&empty_file),
        crate::bwrap::SyntheticMountTarget::missing_empty_directory(&empty_dir),
        crate::bwrap::SyntheticMountTarget::missing(&non_empty_file),
        crate::bwrap::SyntheticMountTarget::missing(&missing_file),
    ])
    .expect("register targets");
    fs::write(&non_empty_file, "keep").unwrap();
    cleanup_synthetic_mount_targets(&registrations);

    assert!(!empty_file.exists());
    assert!(!empty_dir.exists());
    assert_eq!(
        std::fs::read_to_string(&non_empty_file).expect("read nonempty file"),
        "keep"
    );
    assert!(!missing_file.exists());
}

#[test]
fn synthetic_mount_registry_root_is_unique_to_effective_user() {
    let effective_uid = unsafe { libc::geteuid() };
    assert_eq!(
        synthetic_mount_registry_root(),
        Path::new("/tmp")
            .canonicalize()
            .expect("resolve temp directory")
            .join(format!(
                "codex-bwrap-synthetic-mount-targets-{effective_uid}"
            ))
    );
}

#[test]
fn cleanup_follows_the_original_parent_and_preserves_replacements() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let moved = temp.path().join("old");
    let outside = temp.path().join("outside");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&outside).unwrap();
    let target = work.join("private");
    let regs = register_synthetic_mount_targets(&[SyntheticMountTarget::missing(&target)]).unwrap();
    fs::rename(&work, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &work).unwrap();
    fs::write(&target, "").unwrap();
    cleanup_synthetic_mount_targets(&regs);
    assert!(!moved.join("private").exists());
    assert!(outside.join("private").is_file());
}

#[test]
fn stale_directory_plans_cannot_adopt_replacements() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings");
    let regs =
        register_synthetic_mount_targets(&[SyntheticMountTarget::missing_empty_directory(&path)])
            .unwrap();
    let stale = active_synthetic_target(&path).unwrap();
    assert_eq!(
        fs::read(&regs[0].marker_file).unwrap(),
        SYNTHETIC_MOUNT_MARKER_SYNTHETIC
    );
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "").unwrap();
    assert!(active_synthetic_target(&path).is_none());
    assert!(register_synthetic_mount_targets(&[stale]).is_err());
    cleanup_synthetic_mount_targets(&regs);
    assert!(path.is_file());
}

#[test]
fn older_directory_markers_hold_a_lease_without_proving_cleanup_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".agents");
    fs::create_dir(&dir).unwrap();
    for contents in [SYNTHETIC_DIRECTORY_MARKER, SYNTHETIC_MOUNT_MARKER_SYNTHETIC] {
        let marker = synthetic_mount_marker_dir(&dir);
        fs::create_dir_all(&marker).unwrap();
        fs::write(marker.join("1"), contents).unwrap();
        let target = active_synthetic_target(&dir).unwrap();
        assert_eq!(target.kind(), SyntheticMountTargetKind::EmptyDirectory);
        let regs = register_synthetic_mount_targets(&[target]).unwrap();
        fs::remove_file(marker.join("1")).unwrap();
        cleanup_synthetic_mount_targets(&regs);
        assert!(dir.is_dir());
    }
}

#[test]
fn cleanup_synthetic_mount_targets_removes_transient_file_after_concurrent_owner_exits() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    let empty_file = temp_dir.path().join(".git");
    let first_target = crate::bwrap::SyntheticMountTarget::missing(&empty_file);

    let first_registrations =
        register_synthetic_mount_targets(&[first_target]).expect("register targets");
    std::fs::write(&empty_file, "").expect("write transient empty file");
    let active_marker = first_registrations[0].marker_dir.join("1");
    std::fs::write(&active_marker, SYNTHETIC_MOUNT_MARKER_SYNTHETIC).expect("write active marker");
    let metadata = std::fs::symlink_metadata(&empty_file).expect("stat empty file");
    let second_target =
        crate::bwrap::SyntheticMountTarget::existing_empty_file(&empty_file, &metadata);
    let second_registrations =
        register_synthetic_mount_targets(std::slice::from_ref(&second_target))
            .expect("register targets");

    cleanup_synthetic_mount_targets(&first_registrations);
    assert!(empty_file.exists());

    std::fs::remove_file(active_marker).expect("remove active marker");
    cleanup_synthetic_mount_targets(&second_registrations);

    assert!(!empty_file.exists());

    // A third launch planned the same bind before the last owner exited.
    assert!(register_synthetic_mount_targets(&[second_target]).is_err());
}

#[test]
fn cleanup_synthetic_mount_targets_preserves_real_pre_existing_empty_file() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    let empty_file = temp_dir.path().join(".git");
    std::fs::write(&empty_file, "").expect("write pre-existing empty file");
    let metadata = std::fs::symlink_metadata(&empty_file).expect("stat empty file");
    let first_target =
        crate::bwrap::SyntheticMountTarget::existing_empty_file(&empty_file, &metadata);
    let second_target =
        crate::bwrap::SyntheticMountTarget::existing_empty_file(&empty_file, &metadata);

    let first_registrations =
        register_synthetic_mount_targets(&[first_target]).expect("register targets");
    let second_registrations =
        register_synthetic_mount_targets(&[second_target]).expect("register targets");

    cleanup_synthetic_mount_targets(&first_registrations);
    cleanup_synthetic_mount_targets(&second_registrations);

    assert!(empty_file.exists());
}

#[test]
fn bwrap_signal_forwarder_terminates_child_and_keeps_parent_alive() {
    let supervisor_pid = unsafe { libc::fork() };
    assert!(supervisor_pid >= 0, "failed to fork supervisor");

    if supervisor_pid == 0 {
        run_bwrap_signal_forwarder_test_supervisor();
    }

    let (_, status) = wait_for_child(supervisor_pid);
    assert!(libc::WIFEXITED(status), "supervisor status: {status}");
    assert_eq!(libc::WEXITSTATUS(status), 0);
}

#[cfg(test)]
fn run_bwrap_signal_forwarder_test_supervisor() -> ! {
    let child_pid = unsafe { libc::fork() };
    if child_pid < 0 {
        unsafe {
            libc::_exit(2);
        }
    }

    if child_pid == 0 {
        loop {
            unsafe {
                libc::pause();
            }
        }
    }

    install_bwrap_signal_forwarders(child_pid);
    unsafe {
        libc::raise(libc::SIGTERM);
    }

    let (_, status) = wait_for_child(child_pid);
    let child_terminated_by_sigterm =
        libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGTERM;
    unsafe {
        libc::_exit(if child_terminated_by_sigterm { 0 } else { 1 });
    }
}

#[test]
fn managed_proxy_inner_command_includes_route_spec() {
    let permission_profile = read_only_permission_profile();
    for managed_network in [
        ManagedNetworkSandboxContext::default(),
        ManagedNetworkSandboxContext {
            transparent_tcp: false,
            loopback_ports: vec![8080, 9090],
            allow_local_binding: true,
            allow_unix_sockets: vec!["/tmp/daemon.sock".to_string()],
            dangerously_allow_all_unix_sockets: true,
        },
    ] {
        let args = build_inner_seccomp_command(InnerSeccompCommandArgs {
            program: Path::new("/codex"),
            sandbox_policy_cwd: Path::new("/tmp"),
            command_cwd: Some(Path::new("/tmp/link")),
            permission_profile: &permission_profile,
            managed_network: Some(managed_network.clone()),
            proxy_route_spec: Some("{\"routes\":[]}".to_string()),
            command: vec!["/bin/true".to_string()],
        });

        assert!(args.iter().any(|arg| arg == "--proxy-route-spec"));
        assert!(args.iter().any(|arg| arg == "{\"routes\":[]}"));
        let parsed = LinuxSandboxCommand::try_parse_from(args)
            .expect("inner command should preserve the managed network policy");
        assert_eq!(parsed.managed_network, Some(managed_network));
    }
}

#[test]
fn managed_network_policy_alone_enables_proxy_mode() {
    let parsed = LinuxSandboxCommand::try_parse_from([
        "codex-linux-sandbox",
        "--sandbox-policy-cwd",
        "/tmp",
        "--managed-network",
        "{}",
        "--",
        "/bin/true",
    ])
    .expect("managed network context should enable proxy mode on its own");
    assert_eq!(
        parsed.managed_network,
        Some(ManagedNetworkSandboxContext::default())
    );
}

#[test]
fn malformed_managed_network_policy_is_rejected() {
    let error = LinuxSandboxCommand::try_parse_from([
        "codex-linux-sandbox",
        "--sandbox-policy-cwd",
        "/tmp",
        "--managed-network",
        "{\"dangerouslyAllowAllUnixSockets\":\"true\"}",
        "--",
        "/bin/true",
    ])
    .expect_err("managed network policy should reject a non-boolean grant");
    assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
}

#[test]
fn inner_command_includes_permission_profile_flag() {
    let permission_profile = read_only_permission_profile();
    let args = build_inner_seccomp_command(InnerSeccompCommandArgs {
        program: Path::new("/codex"),
        sandbox_policy_cwd: Path::new("/tmp"),
        command_cwd: Some(Path::new("/tmp/link")),
        permission_profile: &permission_profile,
        managed_network: None,
        proxy_route_spec: None,
        command: vec!["/bin/true".to_string()],
    });

    assert!(args.iter().any(|arg| arg == "--permission-profile"));
    assert!(
        args.windows(2)
            .any(|window| { window == ["--command-cwd", "/tmp/link"] })
    );
}

#[test]
fn non_managed_inner_command_omits_route_spec() {
    let permission_profile = read_only_permission_profile();
    let args = build_inner_seccomp_command(InnerSeccompCommandArgs {
        program: Path::new("/codex"),
        sandbox_policy_cwd: Path::new("/tmp"),
        command_cwd: Some(Path::new("/tmp/link")),
        permission_profile: &permission_profile,
        managed_network: None,
        proxy_route_spec: None,
        command: vec!["/bin/true".to_string()],
    });

    assert!(!args.iter().any(|arg| arg == "--proxy-route-spec"));
    let parsed = LinuxSandboxCommand::try_parse_from(args)
        .expect("unmanaged inner command should preserve ordinary sandbox mode");
    let launch = parsed.permission_profile.expect("inner permission profile");
    assert_eq!(launch.profile, permission_profile);
    assert_eq!(launch.implicit_tmpdir_root, None);
    assert_eq!(parsed.managed_network, None);
}

#[test]
fn managed_proxy_inner_command_requires_route_spec() {
    let result = std::panic::catch_unwind(|| {
        let permission_profile = read_only_permission_profile();
        build_inner_seccomp_command(InnerSeccompCommandArgs {
            program: Path::new("/codex"),
            sandbox_policy_cwd: Path::new("/tmp"),
            command_cwd: Some(Path::new("/tmp/link")),
            permission_profile: &permission_profile,
            managed_network: Some(ManagedNetworkSandboxContext::default()),
            proxy_route_spec: None,
            command: vec!["/bin/true".to_string()],
        })
    });
    assert!(result.is_err());
}

#[test]
fn resolve_permission_profile_derives_runtime_policies() {
    let permission_profile = read_only_permission_profile();
    let resolved = resolve_permission_profile(Some(permission_profile.clone()))
        .expect("profile should resolve");

    assert_eq!(resolved.permission_profile, permission_profile);
    assert_eq!(
        resolved.file_system_sandbox_policy,
        read_only_file_system_policy()
    );
    assert_eq!(
        resolved.network_sandbox_policy,
        NetworkSandboxPolicy::Restricted
    );
}

#[test]
fn resolve_permission_profile_preserves_direct_runtime_profile() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    let docs = temp_dir.path().join("docs");
    std::fs::create_dir_all(&docs).expect("create docs");
    let docs = AbsolutePathBuf::from_absolute_path(&docs).expect("absolute docs");
    let file_system_sandbox_policy = FileSystemSandboxPolicy::restricted(vec![
        codex_protocol::permissions::FileSystemSandboxEntry {
            path: codex_protocol::permissions::FileSystemPath::Special {
                value: codex_protocol::permissions::FileSystemSpecialPath::Root,
            },
            access: codex_protocol::permissions::FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        codex_protocol::permissions::FileSystemSandboxEntry {
            path: docs.into(),
            access: codex_protocol::permissions::FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
    ]);
    let permission_profile = PermissionProfile::from_runtime_permissions(
        &file_system_sandbox_policy,
        NetworkSandboxPolicy::Restricted,
    );
    let resolved = resolve_permission_profile(Some(permission_profile.clone()))
        .expect("profile should resolve");

    assert_eq!(resolved.permission_profile, permission_profile);
    assert_eq!(
        resolved.file_system_sandbox_policy,
        file_system_sandbox_policy
    );
    assert_eq!(
        resolved.network_sandbox_policy,
        NetworkSandboxPolicy::Restricted
    );
}

#[test]
fn resolve_permission_profile_rejects_missing_configuration() {
    let err = resolve_permission_profile(/*permission_profile*/ None)
        .expect_err("missing profile should fail");

    assert_eq!(err, ResolvePermissionProfileError::MissingConfiguration);
}

#[test]
fn apply_seccomp_then_exec_with_legacy_landlock_panics() {
    let result = std::panic::catch_unwind(|| {
        ensure_inner_stage_mode_is_valid(
            /*apply_seccomp_then_exec*/ true, /*use_legacy_landlock*/ true,
        )
    });
    assert!(result.is_err());
}

#[test]
fn valid_inner_stage_modes_do_not_panic() {
    ensure_inner_stage_mode_is_valid(
        /*apply_seccomp_then_exec*/ false, /*use_legacy_landlock*/ false,
    );
    ensure_inner_stage_mode_is_valid(
        /*apply_seccomp_then_exec*/ false, /*use_legacy_landlock*/ true,
    );
    ensure_inner_stage_mode_is_valid(
        /*apply_seccomp_then_exec*/ true, /*use_legacy_landlock*/ false,
    );
}
