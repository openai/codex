use super::SandboxCommand;
use super::SandboxExecutables;
use super::SandboxManager;
use super::SandboxNetwork;
use super::SandboxSelection;
use super::SandboxTransformRequest;
use super::SandboxType;
use super::SandboxablePreference;
use super::get_platform_sandbox;
use super::with_managed_mitm_ca_readable_root;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::NetworkPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use dunce::canonicalize;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use tempfile::TempDir;

#[test]
fn danger_full_access_defaults_to_no_sandbox_without_network_requirements() {
    let manager = SandboxManager::new();
    let sandbox = manager.select_initial(
        &PermissionProfile::Disabled,
        SandboxablePreference::Auto,
        SandboxType::None,
        /*has_managed_network_requirements*/ false,
    );
    assert_eq!(sandbox, SandboxType::None);
}

#[test]
fn danger_full_access_uses_platform_sandbox_with_network_requirements() {
    let manager = SandboxManager::new();
    let expected =
        get_platform_sandbox(/*windows_sandbox_enabled*/ false).unwrap_or(SandboxType::None);
    let sandbox = manager.select_initial(
        &PermissionProfile::Disabled,
        SandboxablePreference::Auto,
        SandboxType::None,
        /*has_managed_network_requirements*/ true,
    );
    assert_eq!(sandbox, expected);
}

#[test]
fn restricted_file_system_uses_platform_sandbox_without_managed_network() {
    let manager = SandboxManager::new();
    let expected =
        get_platform_sandbox(/*windows_sandbox_enabled*/ false).unwrap_or(SandboxType::None);
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        }]),
        NetworkSandboxPolicy::Enabled,
    );
    let sandbox = manager.select_initial(
        &permissions,
        SandboxablePreference::Auto,
        SandboxType::None,
        /*has_managed_network_requirements*/ false,
    );
    assert_eq!(sandbox, expected);
}

#[test]
fn explicit_mxc_only_overrides_the_windows_sandbox() {
    let manager = SandboxManager::new();
    let sandbox = manager.select_initial(
        &PermissionProfile::read_only(),
        SandboxablePreference::Auto,
        SandboxType::WindowsMxc,
        /*has_managed_network_requirements*/ false,
    );
    let expected = if cfg!(windows) {
        SandboxType::WindowsMxc
    } else {
        get_platform_sandbox(/*windows_sandbox_enabled*/ false).unwrap_or(SandboxType::None)
    };
    assert_eq!(sandbox, expected);
}

#[test]
fn unsandboxed_transform_preserves_foreign_cwd_and_unrestricted_file_system_policy() {
    let manager = SandboxManager::new();
    let cwd_uri = if cfg!(windows) {
        PathUri::parse("file:///workspace/remote").expect("POSIX path URI")
    } else {
        PathUri::parse("file:///C:/workspace/remote").expect("Windows path URI")
    };
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::unrestricted(),
        NetworkSandboxPolicy::Restricted,
    );
    let exec_request = manager
        .transform(SandboxTransformRequest {
            command: SandboxCommand {
                program: "true".into(),
                args: Vec::new(),
                cwd: cwd_uri.clone(),
                env: HashMap::new(),
                managed_network: None,
                additional_permissions: None,
            },
            permissions: &permissions,
            workspace_roots: None,
            selection: SandboxSelection::Explicit(SandboxType::None),
            network: SandboxNetwork::new(
                /*enforce_managed_network*/ false,
                /*proxy*/ None,
                Some("remote"),
            ),
            sandbox_policy_cwd: &cwd_uri,
            executables: SandboxExecutables::Launcher(None),
            use_legacy_landlock: false,
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
        })
        .expect("transform")
        .into_command_request()
        .expect("command request");

    assert_eq!(exec_request.cwd, cwd_uri);
    assert_eq!(exec_request.sandbox_policy_cwd, cwd_uri);
    assert_eq!(
        exec_request.network_environment_id.as_deref(),
        Some("remote")
    );
    assert_eq!(
        exec_request.permission_profile.file_system_sandbox_policy(),
        FileSystemSandboxPolicy::unrestricted()
    );
    assert_eq!(
        exec_request.permission_profile.network_sandbox_policy(),
        NetworkSandboxPolicy::Restricted
    );
}

#[cfg(target_os = "macos")]
#[test]
fn symlinked_workspace_reports_seatbelt_preparation_error() {
    use std::os::unix::fs::symlink;

    let manager = SandboxManager::new();
    let temp_dir = TempDir::new().expect("create temp dir");
    let target = temp_dir.path().join("target");
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir(&target).expect("create target");
    symlink(&target, &workspace).expect("create symlinked workspace");
    let workspace = AbsolutePathBuf::from_absolute_path(workspace).expect("absolute workspace");
    let workspace_uri = PathUri::from_abs_path(&workspace);
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::workspace_write(
            &[],
            /*exclude_tmpdir_env_var*/ true,
            /*exclude_slash_tmp*/ true,
        ),
        NetworkSandboxPolicy::Restricted,
    );

    let error = manager
        .transform(SandboxTransformRequest {
            command: SandboxCommand {
                program: "true".into(),
                args: Vec::new(),
                cwd: workspace_uri.clone(),
                env: HashMap::new(),
                managed_network: None,
                additional_permissions: None,
            },
            permissions: &permissions,
            workspace_roots: None,
            selection: SandboxSelection::Explicit(SandboxType::MacosSeatbelt),
            network: Default::default(),
            sandbox_policy_cwd: &workspace_uri,
            executables: SandboxExecutables::Launcher(None),
            use_legacy_landlock: false,
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
        })
        .err()
        .expect("symlinked workspace should be rejected");

    assert!(matches!(
        &error,
        super::SandboxTransformError::SeatbeltPreparation(message)
            if message.contains("symlinked writable roots are not supported")
    ));
    assert!(
        !error.to_string().contains("network proxy"),
        "filesystem error should not be attributed to network proxy: {error}"
    );
}

#[test]
fn transform_additional_permissions_enable_network_for_external_sandbox() {
    let manager = SandboxManager::new();
    let cwd = AbsolutePathBuf::current_dir().expect("current dir");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let permissions = PermissionProfile::External {
        network: NetworkSandboxPolicy::Restricted,
    };
    let temp_dir = TempDir::new().expect("create temp dir");
    let path = AbsolutePathBuf::from_absolute_path(
        canonicalize(temp_dir.path()).expect("canonicalize temp dir"),
    )
    .expect("absolute temp dir");
    let exec_request = manager
        .transform(SandboxTransformRequest {
            command: SandboxCommand {
                program: "true".into(),
                args: Vec::new(),
                cwd: cwd_uri.clone(),
                env: HashMap::new(),
                managed_network: None,
                additional_permissions: Some(AdditionalPermissionProfile {
                    network: Some(NetworkPermissions {
                        enabled: Some(true),
                    }),
                    file_system: Some(FileSystemPermissions::from_read_write_roots(
                        Some(vec![path]),
                        Some(Vec::new()),
                    )),
                }),
            },
            permissions: &permissions,
            workspace_roots: None,
            selection: SandboxSelection::Explicit(SandboxType::None),
            network: Default::default(),
            sandbox_policy_cwd: &cwd_uri,
            executables: SandboxExecutables::Launcher(None),
            use_legacy_landlock: false,
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
        })
        .expect("transform")
        .into_command_request()
        .expect("command request");

    assert_eq!(
        exec_request.permission_profile,
        PermissionProfile::External {
            network: NetworkSandboxPolicy::Enabled,
        }
    );
    assert_eq!(
        exec_request.permission_profile.network_sandbox_policy(),
        NetworkSandboxPolicy::Enabled
    );
}

#[test]
fn transform_additional_permissions_preserves_denied_entries() {
    let manager = SandboxManager::new();
    let cwd = AbsolutePathBuf::current_dir().expect("current dir");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let temp_dir = TempDir::new().expect("create temp dir");
    let workspace_root = AbsolutePathBuf::from_absolute_path(
        canonicalize(temp_dir.path()).expect("canonicalize temp dir"),
    )
    .expect("absolute temp dir");
    let allowed_path = workspace_root.join("allowed");
    let denied_path = workspace_root.join("denied");
    let denied = FileSystemSandboxEntry::new(denied_path.into(), FileSystemAccessMode::Deny);
    let allowed = FileSystemSandboxEntry::new(allowed_path.into(), FileSystemAccessMode::Write);
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
                },
                FileSystemAccessMode::Read,
            ),
            denied.clone(),
        ]),
        NetworkSandboxPolicy::Restricted,
    );
    let workspace = PathUri::from_abs_path(&workspace_root);
    let build_dir = FileSystemSandboxEntry::new(
        workspace_root.join("build").into(),
        FileSystemAccessMode::Write,
    );
    let read = FileSystemSandboxEntry::new(workspace_root.into(), FileSystemAccessMode::Read);
    let additional = AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions {
            entries: vec![
                allowed.clone(),
                FileSystemSandboxEntry::new(
                    FileSystemPath::Special {
                        value: FileSystemSpecialPath::project_roots(Some("build".to_string())),
                    },
                    FileSystemAccessMode::Write,
                ),
            ],
            ..Default::default()
        }),
        ..Default::default()
    };
    for (roots, expected_entries) in [
        (
            std::slice::from_ref(&workspace),
            vec![read, denied.clone(), allowed.clone(), build_dir],
        ),
        (&[][..], vec![denied, allowed]),
    ] {
        let request = SandboxTransformRequest {
            command: SandboxCommand {
                program: "pwd".into(),
                args: Vec::new(),
                cwd: cwd_uri.clone(),
                env: Default::default(),
                managed_network: None,
                additional_permissions: Some(additional.clone()),
            },
            permissions: &permissions,
            workspace_roots: Some(roots),
            selection: SandboxSelection::Explicit(SandboxType::None),
            network: Default::default(),
            sandbox_policy_cwd: &cwd_uri,
            executables: SandboxExecutables::Launcher(None),
            use_legacy_landlock: false,
            windows_sandbox_level: WindowsSandboxLevel::RestrictedToken,
        };
        let exec_request = manager
            .transform(request)
            .expect("transform")
            .into_command_request()
            .expect("command request");
        assert_eq!(
            exec_request.permission_profile,
            PermissionProfile::from_runtime_permissions(
                &FileSystemSandboxPolicy::restricted(expected_entries),
                NetworkSandboxPolicy::Restricted,
            )
        );
    }
}

#[test]
fn managed_mitm_ca_bundle_becomes_readable_for_restricted_sandbox() {
    let cwd = TempDir::new().expect("create cwd");
    let cwd =
        AbsolutePathBuf::from_absolute_path(canonicalize(cwd.path()).expect("canonicalize cwd"))
            .expect("absolute cwd");
    let managed_bundle_dir = TempDir::new().expect("create managed bundle dir");
    let managed_bundle_path =
        AbsolutePathBuf::from_absolute_path(managed_bundle_dir.path().join("ca-bundle.pem"))
            .expect("absolute managed bundle path");
    let permission_profile = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
            path: cwd.clone().into(),
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        }]),
        NetworkSandboxPolicy::Restricted,
    );

    let permission_profile = with_managed_mitm_ca_readable_root(
        permission_profile,
        Some(&managed_bundle_path),
        cwd.as_path(),
    );
    let (file_system_sandbox_policy, _) = permission_profile.to_runtime_permissions();

    assert_eq!(
        file_system_sandbox_policy,
        FileSystemSandboxPolicy::restricted(vec![
            FileSystemSandboxEntry {
                path: cwd.into(),
                access: FileSystemAccessMode::Read,
                missing_path_behavior: None,
            },
            FileSystemSandboxEntry {
                path: managed_bundle_path.into(),
                access: FileSystemAccessMode::Read,
                missing_path_behavior: None,
            },
        ])
    );
}

fn test_request<'a>(
    cwd: &'a PathUri,
    permissions: &'a PermissionProfile,
) -> SandboxTransformRequest<'a> {
    SandboxTransformRequest {
        command: SandboxCommand {
            program: "true".into(),
            args: Vec::new(),
            cwd: cwd.clone(),
            env: HashMap::new(),
            managed_network: None,
            additional_permissions: None,
        },
        permissions,
        workspace_roots: None,
        selection: SandboxSelection::Explicit(SandboxType::None),
        network: Default::default(),
        sandbox_policy_cwd: cwd,
        executables: SandboxExecutables::Launcher(None),
        use_legacy_landlock: false,
        windows_sandbox_level: WindowsSandboxLevel::Disabled,
    }
}

#[cfg(unix)]
#[test]
fn helper_rebinds_temporary_directory_and_workspace_grants() -> anyhow::Result<()> {
    use FileSystemAccessMode::Read;
    use FileSystemAccessMode::Write;

    let directory = TempDir::new()?;
    let cwd = PathUri::from_host_native_path(directory.path().canonicalize()?)?;
    let operation = SandboxManager::for_file_system_helpers().operation;
    for (workspace, scratch, access) in [
        ("a", "one", Read),
        ("a", "two", Read),
        ("b", "two", Read),
        ("b", "two", Write),
        ("a", "three", Read),
        ("b", "three", Read),
    ] {
        let workspace = cwd.join(workspace)?;
        let scratch = cwd.join(scratch)?;
        let special =
            |value, access| FileSystemSandboxEntry::new(FileSystemPath::Special { value }, access);
        let profile = |entries| {
            PermissionProfile::from_runtime_permissions(
                &FileSystemSandboxPolicy::restricted(entries),
                NetworkSandboxPolicy::Restricted,
            )
        };
        let permissions = profile(vec![
            special(
                FileSystemSpecialPath::project_roots(/*subpath*/ None),
                access,
            ),
            special(FileSystemSpecialPath::Tmpdir, Read),
        ]);
        let mut request = test_request(&cwd, &permissions);
        request.workspace_roots = Some(std::slice::from_ref(&workspace));
        request.selection = SandboxSelection::Explicit(SandboxType::LinuxSeccomp);
        request
            .command
            .env
            .insert("TMPDIR".into(), scratch.inferred_native_path_string());
        let resolved =
            super::PreparedLaunchPolicy::resolve(permissions.clone(), &request, &operation, &[])?;
        assert_eq!(
            resolved.permissions,
            profile(vec![
                FileSystemSandboxEntry::new(workspace.into(), access),
                FileSystemSandboxEntry::new(scratch.into(), Read),
                special(FileSystemSpecialPath::Minimal, Read),
            ])
        );
    }
    let super::SandboxOperation::FileSystemHelper(cache) = operation else {
        unreachable!()
    };
    // The two read policies and the write policy survive workspace switches.
    // Changes to TMPDIR are applied after looking up the workspace rules.
    assert_eq!(cache.lock().expect("policy cache").len(), 3);
    Ok(())
}

#[cfg(unix)]
#[test]
fn windows_token_filesystem_helper_is_unavailable_on_unix() {
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir().expect("current dir"));
    let request = SandboxTransformRequest {
        permissions: &PermissionProfile::read_only(),
        workspace_roots: Some(std::slice::from_ref(&cwd)),
        windows_sandbox_level: WindowsSandboxLevel::RestrictedToken,
        selection: SandboxSelection::Explicit(SandboxType::WindowsRestrictedToken),
        ..test_request(&cwd, &PermissionProfile::Disabled)
    };

    assert!(matches!(
        SandboxManager::for_file_system_helpers().transform(request),
        Err(super::SandboxTransformError::SandboxUnavailable)
    ));
}

#[cfg(unix)]
fn transform_linux_seccomp_request(
    codex_linux_sandbox_exe: &std::path::Path,
    manager: SandboxManager,
) -> super::WrappedSandboxCommand {
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir().expect("current dir"));
    manager
        .transform(SandboxTransformRequest {
            executables: SandboxExecutables::Launcher(Some(codex_linux_sandbox_exe)),
            selection: SandboxSelection::Explicit(SandboxType::LinuxSeccomp),
            ..test_request(&cwd, &PermissionProfile::Disabled)
        })
        .expect("transform")
}

#[cfg(target_os = "linux")]
#[test]
fn transform_linux_seccomp_preserves_helper_path_in_arg0_when_available() {
    let codex_linux_sandbox_exe = std::path::PathBuf::from("/tmp/codex-linux-sandbox");
    let exec_request =
        transform_linux_seccomp_request(&codex_linux_sandbox_exe, SandboxManager::new()).request;

    assert_eq!(
        exec_request.arg0,
        Some(codex_linux_sandbox_exe.to_string_lossy().into_owned())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn transform_linux_seccomp_uses_helper_alias_when_launcher_is_not_helper_path() {
    let codex_linux_sandbox_exe = std::path::PathBuf::from("/tmp/codex");
    for (mode, first_helper_arg) in [
        (
            crate::LinuxSandboxPidNamespace::Isolate,
            "--sandbox-policy-cwd",
        ),
        (
            crate::LinuxSandboxPidNamespace::Inherit,
            "--inherit-pid-namespace",
        ),
    ] {
        let exec_request = transform_linux_seccomp_request(
            &codex_linux_sandbox_exe,
            SandboxManager::new().with_linux_sandbox_pid_namespace(mode),
        )
        .request;
        assert_eq!(exec_request.arg0, Some("codex-linux-sandbox".to_string()));
        assert_eq!(exec_request.command[1], first_helper_arg);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn inherited_terminal_preserves_native_linux_helper_and_uses_its_dispatch_name()
-> anyhow::Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir()?;
    let alias = OsStr::new(crate::linux::CODEX_LINUX_SANDBOX_ARG0);
    let alias_path = dir.path().join(alias);
    for (helper, expected_arg0) in [
        (alias_path.clone(), alias_path.as_os_str()),
        (dir.path().join("codex"), alias),
        #[cfg(target_os = "linux")]
        (
            dir.path().join(OsStr::from_bytes(b"cli-\xff")).join(alias),
            alias,
        ),
    ] {
        std::fs::create_dir_all(helper.parent().expect("helper directory"))?;
        symlink("/bin/sh", &helper)?;
        let mut wrapped =
            transform_linux_seccomp_request(&helper, SandboxManager::for_inherited_terminal(&[]));
        let facts = wrapped.integrity_request(Default::default());
        assert_eq!(facts.launcher, Some(helper.as_os_str()));
        // Run a shell probe with the executable and argv[0] produced by the Linux backend.
        let probe = ["-c", r#"printf '%s' "$0""#];
        wrapped.request.command.truncate(1);
        let mut child = wrapped.into_direct_command()?;
        assert_eq!(child.get_program(), helper.as_os_str());
        let output = child.args(probe).output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected_arg0.as_bytes());

        let mut wrapped = transform_linux_seccomp_request(&helper, SandboxManager::new());
        wrapped
            .request
            .command
            .splice(1.., probe.map(str::to_owned));
        let mut child = wrapped
            .spawn(crate::SpawnOptions {
                tty: true,
                stdin_open: true,
                inherited_fds: codex_utils_pty::ChildFds::Inherited(&[]),
            })
            .await?;
        let mut output = Vec::new();
        while let Some(bytes) = child.stdout_rx.recv().await {
            output.extend(bytes);
        }
        assert_eq!(
            (child.exit_rx.await?, output),
            (0, expected_arg0.as_bytes().to_vec())
        );
    }
    Ok(())
}

#[tokio::test]
async fn native_launch_preserves_borrowed_proxy_credentials() -> anyhow::Result<()> {
    use codex_network_proxy::CREDENTIAL_BROKER_ACTIVE_ENV_KEY;
    use codex_network_proxy::ManagedProxyRouting;
    use codex_utils_path_uri::Platform;

    let proxy = test_network_proxy(
        ManagedProxyRouting::SharedIngress,
        /*credential_masking*/ false,
    )
    .await?;
    let handle = proxy.run().await?;
    let dir = tempfile::tempdir()?;
    let access_key = dir.path().join("access-key");
    let secret_key = dir.path().join("secret-key");
    std::fs::write(&access_key, "aws-test-access-key")?;
    std::fs::write(&secret_key, "aws-test-secret-key")?;
    let mut config = proxy.current_cfg().await?;
    config.set_credential_broker_enabled(/*enabled*/ true);
    config.mitm_hooks = serde_json::from_value(serde_json::json!([{
        "host": "s3.amazonaws.com",
        "match": {"schemes": ["https"], "ports": [443], "methods": ["GET"], "path_prefixes": ["/"]},
        "actions": {"aws_sigv4": {
            "placeholder_access_key_id": "A", "region": "us-east-1", "service": "s3",
            "access_key_id": {"file": access_key}, "secret_access_key": {"file": secret_key}
        }}
    }]))?;
    proxy
        .replace_config_state(codex_network_proxy::ConfigState::new(
            config,
            Default::default(),
            Platform::native(),
        )?)
        .await?;
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir()?);
    let environment_id = Some("native");
    let token = format!("ghp_{}", "x".repeat(36));
    let raw = HashMap::from([
        ("GH_HOST".into(), "github.enterprise.example".into()),
        ("GH_ENTERPRISE_TOKEN".into(), token.clone()),
        (CREDENTIAL_BROKER_ACTIVE_ENV_KEY.into(), "1".into()),
        (
            "CODEX_NETWORK_PROXY_BROKERED_CREDENTIALS".into(),
            "[]".into(),
        ),
    ]);
    let prepared = proxy.prepare_for_optional_environment(raw.clone(), environment_id)?;
    assert_ne!(prepared.env["GH_ENTERPRISE_TOKEN"], token);
    assert_eq!(prepared.env["AWS_ACCESS_KEY_ID"], "A");

    let mut stale = prepared.env.clone();
    stale.insert("GH_HOST".into(), "https://bad.example/path".into());
    stale.insert(
        "CODEX_NETWORK_PROXY_BROKERED_CREDENTIALS".into(),
        "[]".into(),
    );
    let mut powershell = prepared.env.clone();
    proxy.restore_and_disable_brokered_credentials(&mut powershell, &mut []);
    assert!(!powershell.contains_key(CREDENTIAL_BROKER_ACTIVE_ENV_KEY));
    assert_eq!(powershell["GH_ENTERPRISE_TOKEN"], token);
    assert_eq!(powershell["AWS_ACCESS_KEY_ID"], "A");

    let context = Some(prepared.sandbox_context);
    for (env, context, expected) in [
        (&raw, None, &prepared.env),
        (&stale, context.clone(), &stale),
        (&powershell, context, &powershell),
    ] {
        let request = SandboxManager::new()
            .transform(SandboxTransformRequest {
                command: SandboxCommand {
                    program: "echo".into(),
                    args: vec![],
                    cwd: cwd.clone(),
                    env: env.clone(),
                    managed_network: context,
                    additional_permissions: None,
                },
                network: SandboxNetwork::new(
                    /*enforce_managed_network*/ false,
                    Some(&proxy),
                    environment_id,
                ),
                windows_sandbox_level: WindowsSandboxLevel::Disabled,
                ..test_request(&cwd, &PermissionProfile::Disabled)
            })?
            .into_command_request()?;
        assert!(request.network.is_some());
        assert_eq!(request.network_environment_id.as_deref(), environment_id);
        assert_eq!(&request.env, expected);
    }
    #[cfg(unix)]
    {
        // The proxy masks the credential embedded in TMPDIR before Linux binds its write grant.
        let raw_tmp = std::path::Path::new("/codex-snapshot-proxy-test").join(&token);
        let permissions = PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Tmpdir,
                },
                FileSystemAccessMode::Write,
            )]),
            NetworkSandboxPolicy::Restricted,
        );
        let mut request = test_request(&cwd, &permissions);
        request.command.env = raw;
        request.selection = SandboxSelection::Explicit(SandboxType::LinuxSeccomp);
        request.network = SandboxNetwork::new(
            /*enforce_managed_network*/ false,
            Some(&proxy),
            environment_id,
        );
        request.executables =
            SandboxExecutables::Launcher(Some(std::path::Path::new("codex-linux-sandbox")));
        request
            .command
            .env
            .insert("TMPDIR".into(), raw_tmp.display().to_string());
        let launch = SandboxManager::new()
            .transform(request)?
            .into_command_request()?;
        let masked_tmp = std::path::Path::new(&launch.env["TMPDIR"]);
        assert_ne!(masked_tmp, raw_tmp);
        let fs = launch.permission_profile.file_system_sandbox_policy();
        let cwd = cwd.to_abs_path()?;
        assert!(fs.can_write_local_path_with_cwd(masked_tmp, &cwd));
        assert!(!fs.can_write_local_path_with_cwd(&raw_tmp, &cwd));
    }
    handle.shutdown().await
}

#[cfg(unix)]
#[tokio::test]
async fn linux_helper_uses_effective_managed_policy() -> anyhow::Result<()> {
    for transparent_tcp in [false, true] {
        check_linux_managed_policy(transparent_tcp).await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn proxy_allowing_all_unix_sockets() -> anyhow::Result<codex_network_proxy::NetworkProxy> {
    use codex_network_proxy::ConfigReloader;
    use codex_network_proxy::ConfigReloaderFuture;
    use codex_network_proxy::ConfigState;
    use codex_network_proxy::NetworkProxy;
    use codex_network_proxy::NetworkProxyConfig;
    use codex_network_proxy::NetworkProxyConstraints;
    use codex_network_proxy::NetworkProxyState;
    use std::sync::Arc;

    struct TestConfigReloader;
    impl ConfigReloader for TestConfigReloader {
        fn source_label(&self) -> String {
            "sandbox manager test config".to_string()
        }

        fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
            Box::pin(async { Ok(None) })
        }

        fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
            Box::pin(async { Err(anyhow::anyhow!("test config cannot reload")) })
        }
    }

    let state = ConfigState::new(
        NetworkProxyConfig {
            enabled: true,
            dangerously_allow_all_unix_sockets: Some(true),
            ..Default::default()
        },
        NetworkProxyConstraints::default(),
        codex_utils_path_uri::Platform::native(),
    )?;
    NetworkProxy::builder()
        .state(Arc::new(NetworkProxyState::with_reloader(
            state,
            Arc::new(TestConfigReloader),
        )))
        .build_standalone()
        .await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn seatbelt_uses_prepared_route_over_live_proxy() -> anyhow::Result<()> {
    use codex_network_proxy::ManagedNetworkSandboxContext;
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;

    let proxy = proxy_allowing_all_unix_sockets().await?;
    let dir = tempfile::tempdir_in("/tmp")?;
    let cwd = AbsolutePathBuf::from_absolute_path(canonicalize(dir.path())?)?;
    let allowed = cwd.join("allowed.sock");
    let unrelated = cwd.join("unrelated.sock");
    let _allowed_listener = UnixListener::bind(&allowed)?;
    let _unrelated_listener = UnixListener::bind(&unrelated)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let route = ManagedNetworkSandboxContext {
        loopback_ports: vec![port],
        allow_unix_sockets: vec![allowed.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let probe = r#"
import socket, sys
try:
    socket.socket(socket.AF_UNIX).connect(sys.argv[1])
except PermissionError:
    pass
else:
    raise AssertionError("unrelated Unix socket was reachable")
socket.socket(socket.AF_UNIX).connect(sys.argv[2])
socket.create_connection(("127.0.0.1", int(sys.argv[3]))).close()
"#;
    let cwd = PathUri::from_abs_path(&cwd);
    let launch = SandboxManager::new().transform(SandboxTransformRequest {
        command: SandboxCommand {
            program: "/usr/bin/python3".into(),
            args: vec![
                "-c".into(),
                probe.into(),
                unrelated.to_string_lossy().into_owned(),
                allowed.to_string_lossy().into_owned(),
                port.to_string(),
            ],
            cwd: cwd.clone(),
            env: HashMap::new(),
            managed_network: Some(route.into()),
            additional_permissions: None,
        },
        permissions: &PermissionProfile::read_only(),
        workspace_roots: Some(&[]),
        selection: SandboxSelection::Explicit(SandboxType::MacosSeatbelt),
        network: SandboxNetwork::new(
            /*enforce_managed_network*/ true,
            Some(&proxy),
            /*environment_id*/ None,
        ),
        sandbox_policy_cwd: &cwd,
        executables: SandboxExecutables::Launcher(None),
        use_legacy_landlock: false,
        windows_sandbox_level: WindowsSandboxLevel::Disabled,
    })?;
    let output = launch.into_direct_command()?.output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
async fn check_linux_managed_policy(transparent_tcp: bool) -> anyhow::Result<()> {
    use codex_network_proxy::ManagedNetworkSandboxContext;

    let network = proxy_allowing_all_unix_sockets().await?;
    let prepared =
        network.prepare_for_optional_environment(HashMap::new(), /*environment_id*/ None)?;
    let allow_all = prepared.sandbox_context.portable;
    let path_only = ManagedNetworkSandboxContext {
        allow_unix_sockets: vec!["/tmp/daemon.sock".to_string()],
        ..Default::default()
    };
    let denied = ManagedNetworkSandboxContext::default();
    let cwd = AbsolutePathBuf::current_dir()?;
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let manager = SandboxManager::new().with_linux_sandbox_transparent_tcp(transparent_tcp);
    for (label, context, live_proxy, enforce_managed_network, expected) in [
        (
            "missing policy stays managed with restrictive defaults",
            None,
            false,
            true,
            Some(denied.clone()),
        ),
        (
            "path grant stays restricted",
            Some(path_only.clone()),
            false,
            true,
            Some(path_only),
        ),
        (
            "prepared allow-all",
            Some(allow_all.clone()),
            false,
            true,
            Some(allow_all.clone()),
        ),
        (
            "prepared denial overrides live allow-all",
            Some(denied.clone()),
            true,
            true,
            Some(denied),
        ),
        (
            "live proxy fallback",
            None,
            true,
            true,
            Some(allow_all.clone()),
        ),
        ("no managed network", Some(allow_all), true, false, None),
    ] {
        let prepared = manager.transform(SandboxTransformRequest {
            command: SandboxCommand {
                program: "true".into(),
                args: Vec::new(),
                cwd: cwd_uri.clone(),
                env: HashMap::new(),
                managed_network: context.map(Into::into),
                additional_permissions: None,
            },
            permissions: &PermissionProfile::Disabled,
            workspace_roots: None,
            selection: SandboxSelection::Explicit(SandboxType::LinuxSeccomp),
            network: SandboxNetwork::new(
                enforce_managed_network,
                live_proxy.then_some(&network),
                /*environment_id*/ None,
            ),
            sandbox_policy_cwd: &cwd_uri,
            executables: SandboxExecutables::Launcher(Some(std::path::Path::new(
                "/tmp/codex-linux-sandbox",
            ))),
            use_legacy_landlock: false,
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
        })?;
        let command = prepared.into_command_request()?.command;
        assert_eq!(
            command.iter().any(|arg| arg == "--transparent-tcp"),
            transparent_tcp && expected.is_some(),
            "{label}"
        );
        let transported_context = command
            .windows(2)
            .find(|args| args[0] == "--managed-network")
            .map(|args| serde_json::from_str::<ManagedNetworkSandboxContext>(&args[1]))
            .transpose()?;
        assert_eq!(transported_context, expected, "{label}");
    }

    Ok(())
}

async fn test_network_proxy(
    managed_proxy_routing: codex_network_proxy::ManagedProxyRouting,
    credential_masking: bool,
) -> anyhow::Result<codex_network_proxy::NetworkProxy> {
    use codex_network_proxy::NetworkProxy;
    use codex_network_proxy::NetworkProxyConfig;
    use codex_network_proxy::NetworkProxyState;
    use codex_network_proxy::RemoteNetworkProxyConfig;
    use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
    use codex_utils_path_uri::Platform;

    let mut config = RemoteNetworkProxyConfig::from_effective_config(&NetworkProxyConfig {
        enabled: true,
        enable_socks5: false,
        ..Default::default()
    })?;
    if credential_masking {
        config.enable_credential_masking(Default::default());
    }
    let state = NetworkProxyState::from_remote_launch_config(
        RemoteNetworkProxyLaunchConfig::new(config),
        Platform::native(),
        &Default::default(),
        &HashMap::new(),
    )?;
    NetworkProxy::builder()
        .state(state.into())
        .managed_proxy_routing(managed_proxy_routing)
        .build()
        .await
}

#[test]
fn borrowed_proxy_prepares_matching_child_and_sandbox_routes() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--ignored", "borrowed_proxy_child"])
        .env("CODEX_HOME", home.path())
        .status()?;
    assert!(status.success() && home.path().join("proxy").is_dir());
    Ok(())
}

#[tokio::test]
#[ignore = "run with an isolated CODEX_HOME by borrowed_proxy_prepares_matching_child_and_sandbox_routes"]
async fn borrowed_proxy_child() -> anyhow::Result<()> {
    use codex_network_proxy::ManagedNetworkSandboxContext;
    use codex_network_proxy::ManagedProxyRouting;
    use codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY;
    use std::path::Path;
    let proxy = test_network_proxy(
        ManagedProxyRouting::DedicatedListeners,
        /*credential_masking*/ true,
    )
    .await?;
    let owner = proxy.run().await?;
    let scoped = proxy.for_execution(
        "env",
        "call",
        "token".into(),
        /*environment_policy*/ None,
        /*fallback_policy_decider*/ None,
    )?;
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir()?);
    let prepare = |env| scoped.prepare_for_optional_environment(env, Some("env"));
    let active =
        AbsolutePathBuf::from_absolute_path(&prepare(HashMap::new())?.env["CURL_CA_BUNDLE"])?;
    let external = active.parent().unwrap().join("external");
    std::fs::create_dir_all(&external)?;
    let inherited = external.join(active.file_name().unwrap());
    std::fs::copy(&active, &inherited)?;
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(Vec::new()),
        NetworkSandboxPolicy::Restricted,
    );
    let env = HashMap::from([(
        "CODEX_CA_CERTIFICATE".into(),
        inherited.display().to_string(),
    )]);
    let transform = |env, route| -> anyhow::Result<_> {
        let mut request = test_request(&cwd, &permissions);
        request.command.env = env;
        request.command.managed_network = route;
        request.selection = SandboxSelection::Explicit(SandboxType::LinuxSeccomp);
        request.executables = SandboxExecutables::Launcher(Some(Path::new("codex-linux-sandbox")));
        request.network = SandboxNetwork::new(
            /*enforce_managed_network*/ true,
            Some(&scoped),
            Some("env"),
        );
        Ok(SandboxManager::new()
            .transform(request)?
            .into_command_request()?)
    };
    let request = transform(env.clone(), None)?;
    assert_eq!(
        request.env["CODEX_CA_CERTIFICATE"],
        inherited.display().to_string()
    );
    assert_eq!(Path::new(&request.env["CURL_CA_BUNDLE"]), active.as_path());
    let policy = request.permission_profile.file_system_sandbox_policy();
    let roots = policy.get_readable_roots_with_cwd(&cwd.to_abs_path()?);
    assert_eq!(roots, [active]);
    let addr: std::net::SocketAddr = request.env["HTTP_PROXY"]
        .strip_prefix("http://")
        .expect("managed HTTP proxy")
        .parse()?;
    assert_ne!(
        addr,
        proxy.local_runtime().unwrap().http_addr(),
        "must use the execution's listener"
    );
    assert_eq!(request.env[PROXY_ATTRIBUTION_TOKEN_ENV_KEY], "token");
    let route = request
        .command
        .windows(2)
        .find(|args| args[0] == "--managed-network")
        .expect("sandbox must use the child's route");
    let context: ManagedNetworkSandboxContext = serde_json::from_str(&route[1])?;
    assert_eq!(context.loopback_ports, [addr.port()]);

    let prepared = prepare(env.clone())?;
    let mut config = proxy.current_cfg().await?;
    config.set_credential_broker_enabled(/*enabled*/ false);
    config.mitm = false;
    proxy
        .replace_config_state(codex_network_proxy::ConfigState::new(
            config,
            Default::default(),
            codex_utils_path_uri::Platform::native(),
        )?)
        .await?;
    let without_ca = transform(env, None)?;
    assert_eq!(without_ca.permission_profile, permissions);

    let frozen = transform(prepared.env, Some(prepared.sandbox_context))?;
    assert_eq!(frozen.env, request.env);
    assert_eq!(frozen.command, request.command);
    assert_eq!(frozen.permission_profile, request.permission_profile);
    owner.shutdown().await
}

#[cfg(target_os = "windows")]
#[test]
fn windows_wrapper_preserves_only_setup_environment() {
    let mut env = HashMap::from([
        ("Path".to_string(), r"C:\Windows\System32".to_string()),
        ("username".to_string(), "wrong-user".to_string()),
        ("UserProfile".to_string(), r"C:\wrong".to_string()),
        ("SYSTEMROOT".to_string(), r"C:\wrong".to_string()),
    ]);

    super::add_windows_sandbox_wrapper_setup_env_from_vars(
        &mut env,
        [
            ("USERNAME", "alice"),
            ("USERPROFILE", r"C:\Users\alice"),
            ("SystemRoot", r"C:\Windows"),
            ("OPENAI_API_KEY", "secret"),
            ("HTTP_PROXY", "http://127.0.0.1:7890"),
        ]
        .map(|(key, value)| {
            (
                std::ffi::OsString::from(key),
                std::ffi::OsString::from(value),
            )
        }),
        /*registered_core*/ false,
    );

    assert_eq!(
        env,
        HashMap::from([
            ("Path".to_string(), r"C:\Windows\System32".to_string()),
            ("USERNAME".to_string(), "alice".to_string()),
            ("USERPROFILE".to_string(), r"C:\Users\alice".to_string()),
            ("SystemRoot".to_string(), r"C:\Windows".to_string()),
        ])
    );
}

#[cfg(target_os = "windows")]
#[test]
fn wrapper_runtime_selection_uses_the_parent_not_environment_overrides() {
    for registered_core in [false, true] {
        let mut env = HashMap::from([("codex_windows_registered_core".into(), "1".into())]);
        super::add_windows_sandbox_wrapper_setup_env_from_vars(
            &mut env,
            [("CODEX_WINDOWS_REGISTERED_CORE".into(), "0".into())],
            registered_core,
        );
        assert_eq!(
            env,
            if registered_core {
                HashMap::from([("CODEX_WINDOWS_REGISTERED_CORE".into(), "1".into())])
            } else {
                HashMap::new()
            }
        );
    }
}

#[cfg(target_os = "windows")]
#[test]
fn windows_file_system_wrapper_materializes_inner_helper() {
    let codex_home = tempfile::TempDir::new().expect("codex home");
    let helper_dir = tempfile::TempDir::new().expect("helper dir");
    let configured_helper = helper_dir.path().join("configured-codex-helper.exe");
    std::fs::write(&configured_helper, b"helper").expect("write configured helper");
    let cwd = AbsolutePathBuf::from_absolute_path(
        canonicalize(helper_dir.path()).expect("canonical helper directory"),
    )
    .expect("absolute cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let blocked = cwd.join("blocked");
    std::fs::create_dir_all(blocked.as_path()).expect("create blocked path");
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![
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
                path: blocked.into(),
                access: FileSystemAccessMode::Read,
                missing_path_behavior: None,
            },
        ]),
        NetworkSandboxPolicy::Restricted,
    );
    let request = SandboxTransformRequest {
        workspace_roots: Some(std::slice::from_ref(&cwd_uri)),
        ..test_request(&cwd_uri, &permissions)
    };
    let policy = super::PreparedLaunchPolicy::resolve(
        permissions.clone(),
        &request,
        &SandboxManager::for_file_system_helpers().operation,
        &[],
    )
    .expect("resolve helper policy");
    let mut exec_request = super::SandboxExecRequest {
        native_program: None,
        attached_fds: Vec::new(),
        sandbox_override: super::SandboxOverride::NoOverride,
        command: vec![
            configured_helper.display().to_string(),
            "--codex-run-as-fs-helper".to_string(),
        ],
        cwd: cwd_uri.clone(),
        sandbox_policy_cwd: cwd_uri,
        env: HashMap::from([("Path".to_string(), r"C:\Windows\System32".to_string())]),
        network: None,
        network_environment_id: None,
        sandbox: SandboxType::WindowsRestrictedToken,
        windows_sandbox_level: WindowsSandboxLevel::RestrictedToken,
        permission_profile: policy.permissions,
        arg0: None,
    };
    super::wrap_windows_file_system_helper(
        &mut exec_request,
        &policy.workspace_roots,
        codex_home.path(),
        Some(&configured_helper),
    )
    .expect("wrap filesystem helper");

    let inner_env_json = exec_request
        .command
        .windows(2)
        .find(|args| args[0] == "--env-json")
        .expect("inner command environment");
    assert_eq!(
        serde_json::from_str::<HashMap<String, String>>(&inner_env_json[1])
            .expect("decode inner command environment"),
        HashMap::from([("Path".to_string(), r"C:\Windows\System32".to_string())])
    );

    let separator_index = exec_request
        .command
        .iter()
        .position(|arg| arg == "--")
        .expect("wrapper argv separator");
    let materialized_helper = std::path::PathBuf::from(&exec_request.command[separator_index + 1]);
    assert_eq!(exec_request.sandbox, SandboxType::None);
    assert_eq!(
        exec_request.command.first(),
        Some(&configured_helper.display().to_string())
    );
    assert!(
        exec_request
            .command
            .iter()
            .any(|arg| arg == "--run-as-windows-sandbox")
    );
    assert!(
        exec_request
            .command
            .iter()
            .any(|arg| arg == "--preserve-proxy-settings")
    );
    assert!(
        exec_request
            .command
            .iter()
            .any(|arg| arg == "--deny-write-paths-json")
    );
    assert_eq!(
        exec_request.command[separator_index + 2],
        "--codex-run-as-fs-helper"
    );
    assert_eq!(
        materialized_helper
            .parent()
            .and_then(std::path::Path::file_name),
        Some(std::ffi::OsStr::new(".sandbox-bin"))
    );
    assert!(materialized_helper.exists());
}

#[cfg(windows)]
#[test]
fn restricted_token_uses_only_the_supplied_workspace_roots() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let base = AbsolutePathBuf::from_absolute_path(dunce::canonicalize(temp.path())?)?;
    let writable = base.join("writable");
    let roots: &[PathUri] = &[PathUri::from_abs_path(&writable)];
    let read_only = base.join("read-only-cwd");
    let permissions = PermissionProfile::workspace_write_with(
        &[],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );

    let manager = SandboxManager::new()
        .with_windows_token_session(crate::WindowsSandboxProxySettingsMode::Preserve);
    for (cwd, roots) in [
        (writable.join("subdir"), roots),
        (read_only.clone(), roots),
        (read_only, &[]),
    ] {
        std::fs::create_dir_all(&cwd)?;
        let cwd_uri = PathUri::from_abs_path(&cwd);
        let wrapped = manager.transform(SandboxTransformRequest {
            workspace_roots: Some(roots),
            selection: SandboxSelection::Explicit(SandboxType::WindowsRestrictedToken),
            windows_sandbox_level: WindowsSandboxLevel::RestrictedToken,
            ..test_request(&cwd_uri, &permissions)
        })?;
        let session = wrapped.windows_session.expect("restricted-token session");
        let writable_roots = wrapped
            .request
            .permission_profile
            .file_system_sandbox_policy()
            .get_writable_roots_with_cwd(&cwd)
            .into_iter()
            .map(|root| root.root)
            .collect::<Vec<_>>();
        let expected_roots = if roots.is_empty() {
            &[]
        } else {
            std::slice::from_ref(&writable)
        };
        assert_eq!(writable_roots, expected_roots);
        assert_eq!(session.workspace_roots, expected_roots);
    }
    Ok(())
}

#[test]
fn restricted_token_preserves_read_only_carveouts_at_a_volume_root() -> anyhow::Result<()> {
    let cwd = AbsolutePathBuf::current_dir()?;
    let root = AbsolutePathBuf::from_absolute_path(cwd.ancestors().last().expect("volume root"))?;
    // Exercise policy preparation without installing ACLs on the test host.
    let read_only = root.join("codex-test-read-only");
    let mut file_system = FileSystemSandboxPolicy::workspace_write(
        &[],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    file_system.entries.push(FileSystemSandboxEntry::new(
        read_only.clone().into(),
        FileSystemAccessMode::Read,
    ));
    let profile =
        PermissionProfile::from_runtime_permissions(&file_system, NetworkSandboxPolicy::Restricted);
    let overrides = crate::WindowsSandboxFilesystemOverrides::resolve(
        SandboxType::WindowsRestrictedToken,
        &profile,
        &root,
        WindowsSandboxLevel::RestrictedToken,
        &HashMap::new(),
    )
    .expect("prepare volume-root workspace")
    .expect("read-only child");
    assert_eq!(overrides.additional_deny_write_paths, [read_only]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn linux_snapshot_environment_cannot_move_a_tmpdir_grant_or_a_home_denial() -> anyhow::Result<()> {
    use FileSystemAccessMode::Read;
    use FileSystemAccessMode::Write;
    use codex_protocol::permissions::FileSystemSandboxPolicyContext;
    use codex_protocol::permissions::ReadDenyMatcher;

    let dir = tempfile::tempdir()?;
    let home = PathUri::from_host_native_path(dir.path().canonicalize()?)?;
    let physical = home.join("real/[project]")?;
    let cwd = home.join("[alias]")?;
    let original = physical.join("C:/tmp[1]")?;
    let backslash = physical.join(r"C:\scratch")?;
    std::fs::create_dir_all(original.to_abs_path()?)?;
    std::os::unix::fs::symlink(physical.to_abs_path()?, cwd.to_abs_path()?)?;
    let redirected = home.join("[project]/C:/tmp[1]")?;
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Root,
                },
                Read,
            ),
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Tmpdir,
                },
                Write,
            ),
            FileSystemSandboxEntry::new(cwd.join(".git")?.into(), Read),
            FileSystemSandboxEntry::new(
                FileSystemPath::GlobPattern {
                    pattern: "~/private/*.env".into(),
                },
                FileSystemAccessMode::Deny,
            ),
        ]),
        NetworkSandboxPolicy::Restricted,
    );
    let prepare = |permissions: &PermissionProfile,
                   launch_home: &str,
                   tmpdir: Option<&str>,
                   use_legacy_landlock: bool| {
        let mut env = HashMap::from([("HOME".into(), launch_home.into())]);
        if let Some(tmpdir) = tmpdir {
            env.insert("TMPDIR".into(), tmpdir.into());
        }
        let mut request = test_request(&cwd, permissions);
        request.command.program = "sh".into();
        request.command.args = vec!["-lc".into(), "pwd".into()];
        request.command.env = env;
        request.selection = SandboxSelection::Explicit(SandboxType::LinuxSeccomp);
        request.executables =
            SandboxExecutables::Launcher(Some(std::path::Path::new("codex-linux-sandbox")));
        request.use_legacy_landlock = use_legacy_landlock;
        SandboxManager::new().transform(request)
    };
    assert!(matches!(
        prepare(
            &permissions,
            &physical.inferred_native_path_string(),
            None,
            /*use_legacy_landlock*/ false
        ),
        Err(super::SandboxTransformError::InvalidPolicy(_))
    ));
    let absolute = original.inferred_native_path_string();
    let absolute_home: &str = &home.inferred_native_path_string();
    // A symbolic tmpdir grant cannot authorize legacy workspace-write access to the cwd.
    let cwd_tmpdir = cwd.inferred_native_path_string();
    assert!(matches!(
        prepare(&permissions, absolute_home, Some(&cwd_tmpdir), /*use_legacy_landlock*/ true),
        Err(super::SandboxTransformError::InvalidPolicy(err)) if err.kind() == std::io::ErrorKind::InvalidInput
    ));
    let from_parent = "../[project]/C:/tmp[1]";
    let from_home = "~//real/[project]/C:/tmp[1]/.";
    for (launch_home, tmpdir, target, original_access) in [
        (absolute_home, Some(from_parent), &original, Write),
        (absolute_home, Some("C:/tmp[1]"), &original, Write),
        (absolute_home, Some(r"C:\scratch"), &backslash, Write),
        (absolute_home, Some(from_home), &original, Write),
        (absolute_home, Some(absolute.as_str()), &original, Write),
        (absolute_home, Some(""), &original, Read),
        (absolute_home, None, &original, Read),
        ("..", Some("~/[project]/C:/tmp[1]"), &original, Write),
    ] {
        let mut wrapped = prepare(
            &permissions,
            launch_home,
            tmpdir,
            /*use_legacy_landlock*/ false,
        )?;
        let shell = ["sh".into(), "-lc".into(), "pwd".into()];
        let (_, _, env) = wrapped
            .shell_snapshot_replay_mut(&shell)
            .expect("snapshot invocation");
        for name in ["TMPDIR", "HOME"] {
            env.insert(name.into(), redirected.inferred_native_path_string());
        }

        // Interpret the policy sent to the Linux helper with the *replay* environment.
        let request = wrapped.into_command_request()?;
        let json = request
            .command
            .windows(2)
            .find(|pair| pair[0] == "--permission-profile")
            .expect("Linux permission profile");
        let wire: serde_json::Value = serde_json::from_str(&json[1])?;
        assert_eq!(
            wire.get("ambient_tmpdir"),
            (original_access == Write)
                .then(|| serde_json::Value::String(target.inferred_native_path_string()))
                .as_ref(),
        );
        let profile: PermissionProfile = serde_json::from_value(wire)?;
        let policy = profile.file_system_sandbox_policy();
        let replay = |name: &str| PathUri::from_host_native_path(&request.env[name]);
        let context = FileSystemSandboxPolicyContext {
            cwd: &cwd,
            workspace_roots: &[],
            user_home_dir: Some(&replay("HOME")?),
            temporary_directories: Some(&[replay("TMPDIR")?]),
        };
        assert_eq!(policy.resolve_access(&redirected, &context), Read);
        assert_eq!(
            policy.resolve_access(&target.join("capture-output")?, &context),
            original_access
        );
        let deny = ReadDenyMatcher::from_context(&policy, &context).expect("home denial");
        assert!(deny.is_read_denied_uri(&home.join("private/token.env")?, &context));
        assert!(!deny.is_read_denied_uri(&redirected.join("private/token.env")?, &context));
    }
    let special =
        |value, access| FileSystemSandboxEntry::new(FileSystemPath::Special { value }, access);
    for (tmpdir, access) in [
        ("", FileSystemAccessMode::Deny),
        ("/", Read),
        ("C:/tmp[1]", FileSystemAccessMode::Deny),
    ] {
        let permissions = PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(vec![
                special(FileSystemSpecialPath::Root, Write),
                special(FileSystemSpecialPath::Tmpdir, access),
            ]),
            NetworkSandboxPolicy::Enabled,
        );
        let prepared = prepare(
            &permissions,
            absolute_home,
            Some(tmpdir),
            /*use_legacy_landlock*/ false,
        )?;
        let argv = prepared.request.command;
        let profile = argv
            .windows(2)
            .find(|pair| pair[0] == "--permission-profile")
            .unwrap();
        let profile: PermissionProfile = serde_json::from_str(&profile[1])?;
        let file_system = profile.file_system_sandbox_policy();
        assert_eq!(
            (
                file_system.has_full_disk_read_access(),
                file_system.has_full_disk_write_access()
            ),
            (access.can_read(), false)
        );
    }
    // A directory-form URI cannot round-trip through the legacy helper wire.
    let alias = PathUri::parse(&format!("{original}/"))?;
    let policy = FileSystemSandboxPolicy::restricted(vec![
        special(FileSystemSpecialPath::Tmpdir, Write),
        FileSystemSandboxEntry::new(alias.into(), Write),
    ]);
    let profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Enabled);
    let invalid = prepare(
        &profile,
        absolute_home,
        Some(&absolute),
        /*use_legacy_landlock*/ false,
    );
    assert!(matches!(
        invalid,
        Err(super::SandboxTransformError::InvalidPolicy(_))
    ));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn self_helper_tracks_gate_changes_after_unlink_without_switching_external_launchers()
-> anyhow::Result<()> {
    use std::cell::Cell;
    use std::os::fd::AsRawFd;

    let package = tempfile::tempdir()?;
    let exe = package.path().join("codex");
    let alias = package.path().join("codex-linux-sandbox");
    let path = package.path().join("bwrap");
    std::fs::write(&path, "A")?;
    let file = std::fs::File::open(&path)?;
    let fd = file.as_raw_fd();
    let baseline = |path: &std::path::Path| {
        transform_linux_seccomp_request(path, SandboxManager::new()).request
    };
    let alias_request = baseline(&alias);
    let exe_request = baseline(&exe);
    let external = package.path().join("external/codex-linux-sandbox");
    let external_request = baseline(&external);
    let (sealed, attempts) = std::sync::mpsc::channel();
    let mut file = Some(file);
    let mut attempt = 0;
    crate::linux::register_self_helper(exe, Some(alias), move || {
        sealed.send(()).unwrap();
        attempt += 1;
        if attempt == 1 {
            return Err(std::io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(file.take())
    });
    std::fs::remove_file(&path)?;
    std::fs::write(&path, "B")?;
    let enabled = Cell::new(false);
    let prepare = |original: &super::SandboxExecRequest| {
        let mut request = original.clone();
        crate::linux::pinned::prepare(original.command[0].as_ref(), &mut request, || enabled.get());
        request
    };
    let original = prepare(&alias_request);
    assert_eq!(original.attached_fds, Vec::<i32>::new());
    enabled.set(true);
    assert_eq!(
        prepare(&external_request).command[0],
        external.to_string_lossy()
    );
    assert_eq!(
        attempts.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    let retry = prepare(&alias_request);
    assert_eq!(retry.command[0], "/proc/self/exe");
    assert_eq!(retry.attached_fds, Vec::<i32>::new());
    for base in [&alias_request, &exe_request] {
        let request = prepare(base);
        assert_eq!(request.command[0], "/proc/self/exe");
        assert_eq!(request.attached_fds, [fd]);
    }
    assert_eq!(attempts.try_iter().count(), 2);
    let fd_path = format!("/proc/self/fd/{fd}");
    assert_eq!(std::fs::read_to_string(&fd_path)?, "A");
    assert!(
        std::process::Command::new("/bin/sh")
            .args(["-c", "test ! -e \"$1\"", "sh", &fd_path])
            .status()?
            .success()
    );
    enabled.set(false);
    assert_eq!(prepare(&alias_request).command, original.command);
    Ok(())
}
