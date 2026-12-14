use super::CreateSeatbeltCommandArgsParams;
use super::GlobMatch;
use super::MACOS_PATH_TO_SEATBELT_EXECUTABLE;
use super::MACOS_SEATBELT_BASE_POLICY;
use super::MacosSeatbeltProfile;
use super::ProxyPolicyInputs;
use super::UnixDomainSocketPolicy;
use super::create_seatbelt_command_args;
use super::create_seatbelt_command_args_with_profile;
use super::dynamic_network_policy_for_network;
use super::normalize_path_for_sandbox;
use super::seatbelt_regex_for_glob;
use super::seatbelt_regex_for_unreadable_glob;
use super::unix_socket_dir_params;
use super::unix_socket_policy;
use codex_network_proxy::ConfigReloader;
use codex_network_proxy::ConfigReloaderFuture;
use codex_network_proxy::ConfigState;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_network_proxy::NetworkMode;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkProxyConfig;
use codex_network_proxy::NetworkProxyConstraints;
use codex_network_proxy::NetworkProxyState;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::permissions::PROTECTED_METADATA_PATH_NAMES;
use codex_protocol::protocol::SandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::ffi::CStr;
use std::ffi::OsStr;
use std::fs;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

fn assert_seatbelt_denied(stderr: &[u8], path: &Path) {
    let stderr = String::from_utf8_lossy(stderr);
    let expected = format!("bash: {}: Operation not permitted\n", path.display());
    assert!(
        stderr == expected
            || stderr
                == format!(
                    "bash: line 1: {}: Operation not permitted\n",
                    path.display()
                )
            || stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted"),
        "unexpected stderr: {stderr}"
    );
}

fn absolute_path(path: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(Path::new(path)).expect("absolute path")
}

fn seatbelt_policy_arg(args: &[String]) -> &str {
    let policy_index = args
        .iter()
        .position(|arg| arg == "-p")
        .expect("seatbelt args should include -p");
    args.get(policy_index + 1)
        .expect("seatbelt args should include policy text")
}

#[cfg(unix)]
fn restricted_write_policy(paths: &[&Path]) -> FileSystemSandboxPolicy {
    let mut entries = vec![FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        },
        FileSystemAccessMode::Read,
    )];
    entries.extend(paths.iter().map(|path| {
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(path)
                .expect("absolute writable path")
                .into(),
            FileSystemAccessMode::Write,
        )
    }));
    FileSystemSandboxPolicy::restricted(entries)
}

fn seatbelt_protected_metadata_name_requirements(root: &Path) -> String {
    let mut root = root.to_string_lossy().to_string();
    while root.len() > 1 && root.ends_with('/') {
        root.pop();
    }
    let root = regex_lite::escape(&root);
    PROTECTED_METADATA_PATH_NAMES
        .iter()
        .map(|name| {
            let name = regex_lite::escape(name);
            if root == "/" {
                format!(r#"(require-not (regex #"^/{name}(/.*)?$"))"#)
            } else {
                format!(r#"(require-not (regex #"^{root}/{name}(/.*)?$"))"#)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct TestConfigReloader;

impl ConfigReloader for TestConfigReloader {
    fn source_label(&self) -> String {
        "seatbelt test config".to_string()
    }

    fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
        Box::pin(async { Ok(None) })
    }

    fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
        Box::pin(async { Err(anyhow::anyhow!("seatbelt test config cannot reload")) })
    }
}

#[test]
fn base_policy_allows_node_cpu_sysctls() {
    assert!(
        MACOS_SEATBELT_BASE_POLICY.contains("(sysctl-name \"machdep.cpu.brand_string\")"),
        "base policy must allow CPU brand lookup for os.cpus()"
    );
    assert!(
        MACOS_SEATBELT_BASE_POLICY.contains("(sysctl-name \"hw.model\")"),
        "base policy must allow hardware model lookup for os.cpus()"
    );
}

#[test]
fn seatbelt_allows_semaphore_limit_sysconf() {
    let workspace = TempDir::new().expect("temp workspace");
    for policy in [
        SandboxPolicy::new_read_only_policy(),
        SandboxPolicy::new_workspace_write_policy(),
    ] {
        // getconf calls the same sysconf used by Python's ProcessPoolExecutor.
        let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command: vec!["/usr/bin/getconf".to_string(), "SEM_NSEMS_MAX".to_string()],
            file_system_sandbox_policy:
                &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
                    &policy,
                    workspace.path(),
                ),
            network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
            sandbox_policy_cwd: workspace.path(),
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        })
        .expect("create seatbelt args");
        let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .current_dir(workspace.path())
            .output()
            .expect("execute semaphore limit query under seatbelt");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
        {
            eprintln!("skipping semaphore limit query: nested Seatbelt is unavailable");
            return;
        }
        assert!(
            output.status.success(),
            "semaphore limit query should succeed under {policy:?}: {stderr}"
        );
    }
}

#[test]
fn base_policy_allows_kmp_registration_shm_read_create_and_unlink() {
    let expected = r##"(allow ipc-posix-shm-read-data
  ipc-posix-shm-write-create
  ipc-posix-shm-write-unlink
  (ipc-posix-name-regex #"^/__KMP_REGISTERED_LIB_[0-9]+$"))"##;

    assert!(
        MACOS_SEATBELT_BASE_POLICY.contains(expected),
        "base policy must allow only KMP registration shm read/create/unlink:\n{MACOS_SEATBELT_BASE_POLICY}"
    );
}

#[test]
fn filesystem_helper_platform_defaults_do_not_grant_applications_directory() {
    let workspace = TempDir::new().expect("temp workspace");
    let workspace_root = AbsolutePathBuf::from_absolute_path(workspace.path())
        .expect("workspace path should be absolute");
    let file_system_policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(
            FileSystemPath::Path {
                path: workspace_root.into(),
            },
            FileSystemAccessMode::Read,
        ),
        FileSystemSandboxEntry::new(
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Minimal,
            },
            FileSystemAccessMode::Read,
        ),
    ]);

    let list_directory = |path: &Path, profile: MacosSeatbeltProfile| {
        let args = create_seatbelt_command_args_with_profile(
            CreateSeatbeltCommandArgsParams {
                command: vec!["/bin/ls".to_string(), path.display().to_string()],
                file_system_sandbox_policy: &file_system_policy,
                network_sandbox_policy: NetworkSandboxPolicy::Restricted,
                sandbox_policy_cwd: workspace.path(),
                enforce_managed_network: false,
                managed_network: None,

                extra_allow_unix_sockets: &[],
            },
            profile,
            /*allowed_symlinked_codex_home*/ None,
        )
        .expect("build restricted seatbelt command");

        Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .current_dir(workspace.path())
            .output()
            .expect("run restricted seatbelt command")
    };

    let allowed = list_directory(workspace.path(), MacosSeatbeltProfile::FileSystemHelper);
    let allowed_stderr = String::from_utf8_lossy(&allowed.stderr);
    if !allowed.status.success()
        && allowed_stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
    {
        return;
    }
    assert!(
        allowed.status.success(),
        "the explicitly allowed workspace should remain readable: {allowed_stderr}"
    );

    let process_allowed = list_directory(Path::new("/Applications"), MacosSeatbeltProfile::Process);
    let process_allowed_stderr = String::from_utf8_lossy(&process_allowed.stderr);
    assert!(
        process_allowed.status.success(),
        "normal process sandboxes should preserve /Applications access: {process_allowed_stderr}"
    );

    let denied = list_directory(
        Path::new("/Applications"),
        MacosSeatbeltProfile::FileSystemHelper,
    );
    let denied_stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        !denied.status.success() && denied_stderr.contains("Operation not permitted"),
        "filesystem helper platform defaults should not grant /Applications: {denied_stderr}"
    );
}

#[test]
fn process_platform_defaults_allow_scratch_without_granting_it_to_filesystem_helpers() {
    let workspace = tempfile::Builder::new()
        .prefix("codex-seatbelt-approved-project-")
        .tempdir_in("/private/tmp")
        .expect("approved project directory");
    let approved_file = workspace.path().join("approved.txt");
    fs::write(&approved_file, "approved-project").expect("write approved project file");
    let workspace_root = AbsolutePathBuf::from_absolute_path(workspace.path())
        .expect("workspace path should be absolute");
    let file_system_policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(
            FileSystemPath::Path {
                path: workspace_root.into(),
            },
            FileSystemAccessMode::Read,
        ),
        FileSystemSandboxEntry::new(
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Minimal,
            },
            FileSystemAccessMode::Read,
        ),
    ]);

    let sandboxed_args = |command: Vec<String>, profile: MacosSeatbeltProfile| {
        create_seatbelt_command_args_with_profile(
            CreateSeatbeltCommandArgsParams {
                command,
                file_system_sandbox_policy: &file_system_policy,
                network_sandbox_policy: NetworkSandboxPolicy::Restricted,
                sandbox_policy_cwd: workspace.path(),
                enforce_managed_network: false,
                managed_network: None,

                extra_allow_unix_sockets: &[],
            },
            profile,
            /*allowed_symlinked_codex_home*/ None,
        )
        .expect("build restricted seatbelt command")
    };

    let run_sandboxed = |command: Vec<String>, profile: MacosSeatbeltProfile| {
        Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(sandboxed_args(command, profile))
            .current_dir(workspace.path())
            .output()
            .expect("run restricted seatbelt command")
    };

    for scratch_root in ["/private/tmp", "/private/var/tmp"] {
        let scratch = tempfile::Builder::new()
            .prefix("codex-seatbelt-process-scratch-")
            .tempdir_in(scratch_root)
            .expect("scratch directory");
        let scratch_file = scratch.path().join("scratch.txt");
        let process_result = run_sandboxed(
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf '%s' 'scratch-access' > \"$1\" && /bin/cat \"$1\"".to_string(),
                "seatbelt-scratch".to_string(),
                scratch_file.display().to_string(),
            ],
            MacosSeatbeltProfile::Process,
        );
        let process_stderr = String::from_utf8_lossy(&process_result.stderr);
        if !process_result.status.success()
            && process_stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
        {
            eprintln!("nested Seatbelt is unavailable; scratch access behavior was not verified");
            break;
        }
        assert!(
            process_result.status.success(),
            "processes should retain scratch read/write access to {scratch_root}: {process_stderr}"
        );
        assert_eq!(process_result.stdout, b"scratch-access");

        let helper_result = run_sandboxed(
            vec!["/bin/cat".to_string(), scratch_file.display().to_string()],
            MacosSeatbeltProfile::FileSystemHelper,
        );
        let helper_stderr = String::from_utf8_lossy(&helper_result.stderr);
        assert!(
            !helper_result.status.success() && helper_stderr.contains("Operation not permitted"),
            "filesystem helpers should not inherit scratch access to {scratch_root}: {helper_stderr}"
        );

        if scratch_root == "/private/tmp" {
            let approved_read = run_sandboxed(
                vec!["/bin/cat".to_string(), approved_file.display().to_string()],
                MacosSeatbeltProfile::FileSystemHelper,
            );
            let approved_stderr = String::from_utf8_lossy(&approved_read.stderr);
            assert!(
                approved_read.status.success(),
                "filesystem helpers should read files in the approved project: {approved_stderr}"
            );
            assert_eq!(approved_read.stdout, b"approved-project");

            let canonicalized = run_sandboxed(
                vec![
                    "/bin/realpath".to_string(),
                    approved_file.display().to_string(),
                ],
                MacosSeatbeltProfile::FileSystemHelper,
            );
            let canonicalize_stderr = String::from_utf8_lossy(&canonicalized.stderr);
            assert!(
                canonicalized.status.success(),
                "filesystem helpers should canonicalize approved project files: {canonicalize_stderr}"
            );
            let expected_path = approved_file
                .canonicalize()
                .expect("canonicalize approved project file");
            assert_eq!(
                canonicalized.stdout,
                format!("{}\n", expected_path.display()).as_bytes()
            );
        }
    }
}

#[test]
fn create_seatbelt_args_routes_network_through_proxy_ports() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Restricted,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![43128, 48081],
            has_proxy_config: true,
            allow_local_binding: false,
            ..ProxyPolicyInputs::default()
        },
    );

    assert!(
        policy.contains("(allow network-outbound (remote ip \"localhost:43128\"))"),
        "expected HTTP proxy port allow rule in policy:\n{policy}"
    );
    assert!(
        policy.contains("(allow network-outbound (remote ip \"localhost:48081\"))"),
        "expected SOCKS proxy port allow rule in policy:\n{policy}"
    );
    assert!(
        !policy.contains("\n(allow network-outbound)\n"),
        "policy should not include blanket outbound allowance when proxy ports are present:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-bind (local ip \"*:*\"))"),
        "policy should not allow local binding unless explicitly enabled:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-inbound (local ip \"localhost:*\"))"),
        "policy should not allow loopback inbound unless explicitly enabled:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-outbound (remote ip \"*:53\"))"),
        "policy should not allow raw DNS unless local binding is explicitly enabled:\n{policy}"
    );
}

#[test]
fn dynamic_network_policy_allows_tls_without_darwin_user_cache_write() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Enabled,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs::default(),
    );

    assert!(
        policy.contains("(global-name \"com.apple.trustd.agent\")"),
        "policy should keep trustd agent access for TLS certificate verification:\n{policy}"
    );
    assert!(
        !policy.contains("DARWIN_USER_CACHE_DIR"),
        "network policy should not grant broad user cache writes:\n{policy}"
    );
}

#[test]
fn explicit_unreadable_paths_are_excluded_from_full_disk_read_and_write_access() {
    let unreadable = absolute_path("/tmp/codex-unreadable");
    let file_system_policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Write,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: unreadable.into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/bin/true".to_string()],
        file_system_sandbox_policy: &file_system_policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: Path::new("/"),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let policy = seatbelt_policy_arg(&args);
    let unreadable_roots = file_system_policy.get_unreadable_roots_with_cwd(Path::new("/"));
    let unreadable_root = unreadable_roots.first().expect("expected unreadable root");
    assert!(
        policy.contains("(require-not (literal (param \"READABLE_ROOT_0_EXCLUDED_0\")))"),
        "expected exact read carveout in policy:\n{policy}"
    );
    assert!(
        policy.contains("(require-not (subpath (param \"READABLE_ROOT_0_EXCLUDED_0\")))"),
        "expected read carveout in policy:\n{policy}"
    );
    assert!(
        policy.contains("(require-not (literal (param \"WRITABLE_ROOT_0_EXCLUDED_0\")))"),
        "expected exact write carveout in policy:\n{policy}"
    );
    assert!(
        policy.contains("(require-not (subpath (param \"WRITABLE_ROOT_0_EXCLUDED_0\")))"),
        "expected write carveout in policy:\n{policy}"
    );
    assert!(
        policy.contains(&seatbelt_protected_metadata_name_requirements(Path::new(
            "/"
        ))),
        "expected metadata protection regex deny requirements in policy:\n{policy}"
    );
    assert!(
        args.iter().any(
            |arg| arg == &format!("-DREADABLE_ROOT_0_EXCLUDED_0={}", unreadable_root.display())
        ),
        "expected read carveout parameter in args: {args:#?}"
    );
    let writable_definitions: Vec<String> = args
        .iter()
        .filter(|arg| arg.starts_with("-DWRITABLE_ROOT_"))
        .cloned()
        .collect();
    assert_eq!(
        writable_definitions,
        vec![
            "-DWRITABLE_ROOT_0=/".to_string(),
            "-DWRITABLE_ROOT_0_EXCLUDED_0=/.codex".to_string(),
            format!("-DWRITABLE_ROOT_0_EXCLUDED_1={}", unreadable_root.display()),
        ],
        "unexpected write carveout parameters in args: {args:#?}"
    );
}

#[test]
fn global_literal_basename_denies_survive_directory_moves() {
    for name in [".env", "credentials", "secret+file.txt"] {
        let temp_dir = TempDir::new().expect("temp dir");
        let root = temp_dir.path().canonicalize().expect("canonical temp dir");
        let workspace = root.join("workspace");
        let destination = root.join("destination");
        for path in [
            workspace.join("staging/chunks"),
            workspace.join("protected"),
            workspace.join("late"),
            workspace.join("private"),
            workspace.join("directory").join(name),
            workspace.join("directory/project/.scoped"),
            workspace.join("directory/project/.scoped-ok"),
            destination.join(".scoped"),
            destination.clone(),
        ] {
            fs::create_dir_all(path).expect("create fixture directory");
        }
        fs::write(workspace.join("staging/chunks/output.js"), "output").expect("build output");
        fs::write(workspace.join("protected").join(name), "secret").expect("protected file");
        fs::write(workspace.join("private/config.json"), "config").expect("scoped file");
        fs::write(
            workspace.join("directory").join(name).join("child"),
            "secret",
        )
        .expect("protected directory child");
        std::os::unix::fs::symlink(
            workspace.join("protected").join(name),
            workspace.join("alias"),
        )
        .expect("protected file alias");
        let nested = workspace.join("vault/sub");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("existing"), "original").unwrap();
        std::os::unix::fs::symlink("vault", workspace.join("view")).unwrap();
        let home = AbsolutePathBuf::from_absolute_path(&workspace).unwrap();
        let redirected = workspace.join("redirected");
        std::os::unix::fs::symlink(&nested, &redirected).unwrap();
        // The name is beneath the denial, but its target has no independent write grant.
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let escape = workspace.join("view/escape");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        let reopened = workspace.join("view/open");
        fs::create_dir(&reopened).unwrap();
        let mut policy =
            restricted_write_policy(&[&workspace, &destination, &nested, &redirected, &reopened]);
        let sub = workspace.join("branch/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("existing"), "private").unwrap();
        std::os::unix::fs::symlink("..", sub.join("up")).unwrap();
        for (path, access) in [
            (escape, FileSystemAccessMode::Write),
            (sub.join("up"), FileSystemAccessMode::Deny),
            (sub, FileSystemAccessMode::Read),
        ] {
            policy.entries.push(FileSystemSandboxEntry::new(
                AbsolutePathBuf::from_absolute_path(path).unwrap().into(),
                access,
            ));
        }
        policy.entries.push(FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(workspace.join("view"))
                .unwrap()
                .into(),
            FileSystemAccessMode::Deny,
        ));
        policy.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: format!("/**/{name}"),
            },
            FileSystemAccessMode::Deny,
        ));
        policy.entries.push(FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(workspace.join("private/config.json"))
                .expect("absolute scoped path")
                .into(),
            FileSystemAccessMode::Deny,
        ));
        policy.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: format!("{}/directory/**/.scoped", workspace.display()),
            },
            FileSystemAccessMode::Deny,
        ));
        let params = CreateSeatbeltCommandArgsParams {
            command: vec![
                "/bin/sh".to_string(),
                "-euc".to_string(),
                r#"
workspace=$1 destination=$2 name=$3
denied() {
    if "$@" > /dev/null 2>&1; then
        echo "unexpectedly allowed: $*" >&2
        exit 1
    fi
}
denied /bin/cat "$workspace/branch/sub/existing"
denied /bin/cat "$workspace/redirected/existing"
denied /bin/cat "$workspace/vault/sub/existing"
for file in existing new; do
    denied /bin/sh -c 'printf changed > "$1"' sh "$workspace/vault/sub/$file"
done
denied /usr/bin/touch "$workspace/../outside/file"
printf allowed > "$workspace/vault/open/file"
/bin/cat "$workspace/vault/open/file"
/bin/mkdir "$workspace/empty"
/bin/rmdir "$workspace/empty"
/bin/mv "$workspace/staging" "$workspace/output"
/bin/rm -r "$workspace/output"
denied /bin/cat "$workspace/protected/$name"
denied /bin/cat "$workspace/alias"
denied /bin/cat "$workspace/directory/$name/child"
denied /bin/cat "$workspace/directory/project/.scoped/child"
denied /usr/bin/touch "$workspace/directory/project/.scoped/new"
/bin/cat "$workspace/directory/project/.scoped-ok/child" "$destination/.scoped/child"
denied /bin/mv "$workspace/directory/$name" "$workspace/exposed-directory"
denied /bin/mv "$workspace/protected/$name" "$workspace/exposed"
denied /bin/rm "$workspace/protected/$name"
denied /usr/bin/touch "$workspace/$name"
denied /bin/mv "$workspace/private" "$workspace/public"
/bin/mv "$workspace/protected" "$workspace/renamed"
denied /bin/cat "$workspace/renamed/$name"
/bin/mv "$workspace/renamed" "$destination/moved"
denied /bin/cat "$destination/moved/$name"
denied /usr/bin/touch "$destination/moved/$name"
/bin/mv "$workspace/late" "$destination/late"
denied /bin/cat "$destination/late/$name"
denied /bin/mv "$workspace" "$destination/workspace"
"#
                .to_string(),
                "sh".to_string(),
                workspace.display().to_string(),
                destination.display().to_string(),
                name.to_string(),
            ],
            file_system_sandbox_policy: &policy,
            network_sandbox_policy: NetworkSandboxPolicy::Restricted,
            sandbox_policy_cwd: &workspace,
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        };
        let args = create_seatbelt_command_args_with_profile(
            params,
            MacosSeatbeltProfile::Process,
            Some(&home),
        )
        .expect("generate full Seatbelt policy");
        // The generated policy must also protect matches absent during preparation.
        fs::write(workspace.join("late").join(name), "late secret").expect("late protected file");
        for path in [
            workspace.join("directory/project/.scoped/child"),
            workspace.join("directory/project/.scoped-ok/child"),
            destination.join(".scoped/child"),
        ] {
            fs::write(path, "fixture").expect("create scoped glob fixture");
        }
        let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .output()
            .expect("execute generated policy");
        assert!(output.status.success(), "{name}: {output:?}");
        assert!(!outside.join("file").exists());
        for (path, contents) in [
            (destination.join("moved").join(name), "secret"),
            (destination.join("late").join(name), "late secret"),
            (workspace.join("private/config.json"), "config"),
            (nested.join("existing"), "original"),
            (reopened.join("file"), "allowed"),
        ] {
            assert_eq!(fs::read_to_string(path).expect("preserved file"), contents);
        }
    }
}

#[test]
fn scoped_or_nonliteral_basename_denies_still_block_directory_moves() {
    let temp_dir = TempDir::new().expect("temp dir");
    let workspace = temp_dir.path().canonicalize().expect("canonical temp dir");
    fs::create_dir(workspace.join("source")).expect("source directory");
    fs::write(workspace.join("source/.env"), "secret").expect("protected file");
    for pattern in [
        "**/.env".to_string(),
        format!("{}/**/.env", workspace.display()),
        format!("{}/*/.env", workspace.display()),
        "/**/source/.env".to_string(),
        "/**/*.env".to_string(),
        "/**/{.env,credentials}".to_string(),
    ] {
        let mut policy = restricted_write_policy(&[&workspace]);
        policy.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: pattern.clone(),
            },
            FileSystemAccessMode::Deny,
        ));
        let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command: vec![
                "/bin/mv".to_string(),
                workspace.join("source").display().to_string(),
                workspace.join("target").display().to_string(),
            ],
            file_system_sandbox_policy: &policy,
            network_sandbox_policy: NetworkSandboxPolicy::Restricted,
            sandbox_policy_cwd: &workspace,
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        })
        .expect("generate full Seatbelt policy");
        let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .output()
            .expect("execute generated policy");
        assert!(!output.status.success(), "{pattern}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Operation not permitted"),
            "{pattern}: {output:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("source/.env")).expect("preserved file"),
            "secret"
        );
    }
}

#[test]
fn nested_protected_paths_cannot_be_bypassed_by_renaming_ancestors() {
    #[derive(Clone, Copy, Debug)]
    enum Protection {
        Deny,
        Read,
        DenyGlob(&'static str),
        DenyGlobAboveRoot,
    }

    for protection in [
        Protection::DenyGlobAboveRoot,
        Protection::DenyGlob(".githu?"),
        Protection::DenyGlob("{.github,.gitlab}"),
        Protection::DenyGlob(r".githu\b"),
        Protection::DenyGlob("*"),
        Protection::Deny,
        Protection::Read,
    ] {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace = temp_dir.path().join("workspace");
        let github = workspace.join(".github");
        let workflows = github.join("workflows");
        let protected_file = workflows.join("release.yml");
        fs::create_dir_all(&workflows).expect("create workflows directory");
        fs::write(&protected_file, "original workflow").expect("write protected workflow");
        let workspace = workspace.canonicalize().expect("canonicalize workspace");
        let destination = workspace.with_file_name("destination");
        fs::create_dir(&destination).expect("create destination");
        let github = github
            .canonicalize()
            .expect("canonicalize github directory");
        let workflows = workflows
            .canonicalize()
            .expect("canonicalize workflows directory");
        let protected_file = protected_file
            .canonicalize()
            .expect("canonicalize protected workflow");
        let workspace_root =
            AbsolutePathBuf::from_absolute_path(&workspace).expect("absolute workspace");
        let protected_path =
            AbsolutePathBuf::from_absolute_path(&protected_file).expect("absolute protected path");
        let (protected_path, protected_access) = match protection {
            Protection::Deny => (
                FileSystemPath::Path {
                    path: protected_path.into(),
                },
                FileSystemAccessMode::Deny,
            ),
            Protection::Read => (
                FileSystemPath::Path {
                    path: protected_path.into(),
                },
                FileSystemAccessMode::Read,
            ),
            Protection::DenyGlob(component) => (
                FileSystemPath::GlobPattern {
                    pattern: format!("{}/{component}/workflows/*.yml", workspace.display()),
                },
                FileSystemAccessMode::Deny,
            ),
            Protection::DenyGlobAboveRoot => (
                FileSystemPath::GlobPattern {
                    pattern: format!(
                        "{}/*/.github/workflows/*.yml",
                        workspace.parent().expect("workspace parent").display()
                    ),
                },
                FileSystemAccessMode::Deny,
            ),
        };
        let glob_pattern = match &protected_path {
            FileSystemPath::GlobPattern { pattern } => Some(pattern.clone()),
            _ => None,
        };
        let mut file_system_policy = FileSystemSandboxPolicy::read_only();
        for root in [&workspace, &destination] {
            file_system_policy.entries.push(FileSystemSandboxEntry::new(
                AbsolutePathBuf::from_absolute_path(root)
                    .expect("absolute writable root")
                    .into(),
                FileSystemAccessMode::Write,
            ));
        }
        file_system_policy
            .entries
            .extend(PROTECTED_METADATA_PATH_NAMES.iter().map(|name| {
                FileSystemSandboxEntry::new(
                    workspace_root.join(*name).into(),
                    FileSystemAccessMode::Write,
                )
            }));
        let unprotected_policy = file_system_policy.clone();
        file_system_policy.entries.push(FileSystemSandboxEntry::new(
            protected_path,
            protected_access,
        ));

        for protected_ancestor in [&workspace, &github, &workflows] {
            let renamed_ancestor = if protected_ancestor == &workspace {
                destination.join("moved")
            } else {
                protected_ancestor.with_extension("renamed")
            };
            let seatbelt_args = |policy| {
                create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
                    command: vec![
                        "/bin/mv".to_string(),
                        protected_ancestor.display().to_string(),
                        renamed_ancestor.display().to_string(),
                    ],
                    file_system_sandbox_policy: policy,
                    network_sandbox_policy: NetworkSandboxPolicy::Restricted,
                    sandbox_policy_cwd: &workspace,
                    enforce_managed_network: false,
                    managed_network: None,

                    extra_allow_unix_sockets: &[],
                })
                .expect("create seatbelt policy")
            };
            let args = seatbelt_args(&file_system_policy);
            let policy = seatbelt_policy_arg(&args);
            let ancestor_deny = match protection {
                Protection::Deny | Protection::Read => {
                    let parameter = args
                        .iter()
                        .find_map(|arg| {
                            let (name, path) = arg.strip_prefix("-D")?.split_once('=')?;
                            (name.starts_with("PROTECTED_ANCESTOR_")
                                && Path::new(path) == protected_ancestor)
                                .then_some(name)
                        })
                        .expect("protected ancestor should have a policy parameter");
                    format!(
                        "(deny file-write-unlink (require-all (vnode-type DIRECTORY) (literal (param \"{parameter}\"))))"
                    )
                }
                Protection::DenyGlob(_) | Protection::DenyGlobAboveRoot => {
                    let pattern = Path::new(glob_pattern.as_deref().expect("deny glob pattern"))
                        .ancestors()
                        .find(|path| {
                            path.components().count() == protected_ancestor.components().count()
                        })
                        .and_then(Path::to_str)
                        .expect("ancestor glob pattern");
                    let regex = seatbelt_regex_for_glob(pattern, GlobMatch::Exact)
                        .expect("ancestor glob should produce a regex");
                    format!(
                        r#"(deny file-write-unlink (require-all (vnode-type DIRECTORY) (regex #"{regex}")))"#
                    )
                }
            };
            assert!(
                policy
                    .find(&ancestor_deny)
                    .expect("protected ancestor deny should be present")
                    > policy
                        .rfind("(allow file-write*")
                        .expect("writable root allowance should be present"),
                "protected ancestor denies must follow broader allowances: {policy}"
            );

            let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
                .args(args)
                .current_dir(temp_dir.path())
                .output()
                .expect("execute seatbelt command");
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !output.status.success()
                && stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
            {
                return;
            }
            assert!(
                !output.status.success(),
                "{protection:?} path must not become accessible by renaming {}",
                protected_ancestor.display()
            );
            assert_eq!(
                fs::read_to_string(&protected_file).expect("read protected workflow"),
                "original workflow"
            );

            if matches!(
                protection,
                Protection::DenyGlob(_) | Protection::DenyGlobAboveRoot
            ) && protected_ancestor == &workflows
            {
                let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
                    .args(seatbelt_args(&unprotected_policy))
                    .current_dir(temp_dir.path())
                    .output()
                    .expect("execute control seatbelt command");
                assert!(output.status.success(), "unprotected ancestor: {output:?}");
            }
        }
    }
}

#[test]
fn prepared_managed_network_context_allows_only_its_proxy_ports() {
    let file_system_policy = FileSystemSandboxPolicy::read_only();
    let managed_network = ManagedNetworkSandboxContext {
        loopback_ports: vec![43123, 48081],
        allow_local_binding: false,
        ..Default::default()
    };
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/bin/true".to_string()],
        file_system_sandbox_policy: &file_system_policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: Path::new("/"),
        enforce_managed_network: true,
        managed_network: Some(&managed_network),

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let policy = seatbelt_policy_arg(&args);
    assert!(policy.contains("(allow network-outbound (remote ip \"localhost:43123\"))"));
    assert!(policy.contains("(allow network-outbound (remote ip \"localhost:48081\"))"));
    assert!(!policy.contains("(allow network-outbound (remote ip \"localhost:9999\"))"));
    assert!(!policy.contains("(allow network-bind (local ip \"*:*\"))"));
    assert!(!policy.contains("(allow network-outbound)\n"));
    assert!(!policy.contains("(allow system-socket (socket-domain AF_UNIX))"));
    assert!(!policy.contains("(allow network-outbound (remote unix-socket))"));
    assert!(!policy.contains("(allow network-bind (local unix-socket))"));
    assert!(
        !args
            .iter()
            .any(|arg| arg.starts_with("-DUNIX_SOCKET_PATH_"))
    );
}

#[test]
fn explicit_unreadable_paths_are_excluded_from_readable_roots() {
    let root = absolute_path("/tmp/codex-readable");
    let unreadable = absolute_path("/tmp/codex-readable/private");
    let file_system_policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry {
            path: root.into(),
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        },
        FileSystemSandboxEntry {
            path: unreadable.into(),
            access: FileSystemAccessMode::Deny,
            missing_path_behavior: None,
        },
    ]);

    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/bin/true".to_string()],
        file_system_sandbox_policy: &file_system_policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: Path::new("/"),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let policy = seatbelt_policy_arg(&args);
    let readable_roots = file_system_policy.get_readable_roots_with_cwd(Path::new("/"));
    let readable_root = readable_roots.first().expect("expected readable root");
    let unreadable_roots = file_system_policy.get_unreadable_roots_with_cwd(Path::new("/"));
    let unreadable_root = unreadable_roots.first().expect("expected unreadable root");
    assert!(
        policy.contains("(require-not (literal (param \"READABLE_ROOT_0_EXCLUDED_0\")))"),
        "expected exact read carveout in policy:\n{policy}"
    );
    assert!(
        policy.contains("(require-not (subpath (param \"READABLE_ROOT_0_EXCLUDED_0\")))"),
        "expected read carveout in policy:\n{policy}"
    );
    assert!(
        args.iter()
            .any(|arg| arg == &format!("-DREADABLE_ROOT_0={}", readable_root.display())),
        "expected readable root parameter in args: {args:#?}"
    );
    assert!(
        args.iter().any(
            |arg| arg == &format!("-DREADABLE_ROOT_0_EXCLUDED_0={}", unreadable_root.display())
        ),
        "expected read carveout parameter in args: {args:#?}"
    );
}

#[test]
fn unreadable_globstar_slash_matches_zero_or_more_directories() {
    let regex = seatbelt_regex_for_unreadable_glob("/tmp/repo/**/*.env");
    assert_eq!(regex.as_deref(), Some(r"^/tmp/repo/(.*/)?[^/]*\.env$"));
    let regex = regex_lite::Regex::new(regex.as_deref().expect("glob should compile"))
        .expect("regex should compile");

    assert!(regex.is_match("/tmp/repo/.env"));
    assert!(regex.is_match("/tmp/repo/app/.env"));
    assert!(regex.is_match("/tmp/repo/app/config.env"));
    assert!(!regex.is_match("/tmp/repo/app/config.toml"));
}

#[test]
fn unreadable_globs_use_git_style_component_matching() {
    let regex = seatbelt_regex_for_unreadable_glob("/tmp/repo/*/file[0-9]?.txt");
    assert_eq!(
        regex.as_deref(),
        Some(r"^/tmp/repo/[^/]*/file[0-9][^/]\.txt$")
    );
    let regex = regex_lite::Regex::new(regex.as_deref().expect("glob should compile"))
        .expect("regex should compile");

    assert!(regex.is_match("/tmp/repo/app/file42.txt"));
    assert!(!regex.is_match("/tmp/repo/app/nested/file42.txt"));
    assert!(!regex.is_match("/tmp/repo/app/file4.txt"));
    assert!(!regex.is_match("/tmp/repo/app/fileab.txt"));
}

#[test]
fn unreadable_globs_support_brace_alternation() {
    let regex = seatbelt_regex_for_unreadable_glob("/tmp/repo/{.env,secrets.yml}");
    assert_eq!(regex.as_deref(), Some(r"^/tmp/repo/(\.env|secrets\.yml)$"));
    let regex = regex_lite::Regex::new(regex.as_deref().expect("glob should compile"))
        .expect("regex should compile");

    assert!(regex.is_match("/tmp/repo/.env"));
    assert!(regex.is_match("/tmp/repo/secrets.yml"));
    assert!(!regex.is_match("/tmp/repo/notes.txt"));
}

#[test]
fn glob_ancestors_close_brace_alternatives_split_by_path_separators() {
    let regex = seatbelt_regex_for_glob("/tmp/repo/{private", GlobMatch::Exact);
    assert_eq!(regex.as_deref(), Some(r"^/tmp/repo/(private)$"));
    let regex = regex_lite::Regex::new(regex.as_deref().expect("ancestor glob should compile"))
        .expect("ancestor regex should compile");

    assert!(regex.is_match("/tmp/repo/private"));
    assert!(!regex.is_match("/tmp/repo/other"));
}

#[test]
fn unreadable_globs_support_backslash_escapes() {
    let regex = seatbelt_regex_for_unreadable_glob(r"/tmp/repo/config\?.env");
    assert_eq!(regex.as_deref(), Some(r"^/tmp/repo/config\?\.env(/.*)?$"));
    let regex = regex_lite::Regex::new(regex.as_deref().expect("glob should compile"))
        .expect("regex should compile");

    assert!(regex.is_match("/tmp/repo/config?.env"));
    assert!(!regex.is_match("/tmp/repo/config1.env"));
}

#[test]
fn unreadable_globs_treat_unclosed_character_classes_as_literals() {
    let regex = seatbelt_regex_for_unreadable_glob("/tmp/repo/[*.env");
    assert_eq!(regex.as_deref(), Some(r"^/tmp/repo/\[[^/]*\.env$"));
    let regex = regex_lite::Regex::new(regex.as_deref().expect("glob should compile"))
        .expect("regex should compile");

    assert!(regex.is_match("/tmp/repo/[local.env"));
    assert!(regex.is_match("/tmp/repo/[.env"));
    assert!(!regex.is_match("/tmp/repo/local.env"));
}

#[cfg(unix)]
#[test]
fn unreadable_glob_policy_includes_canonicalized_static_prefix() {
    use std::os::unix::fs::symlink;

    let temp_dir = TempDir::new().expect("temp dir");
    let real_root = temp_dir.path().join("real-root");
    let link_root = temp_dir.path().join("link-root");
    fs::create_dir(&real_root).expect("create real root");
    symlink(&real_root, &link_root).expect("create symlinked root");

    let real_root = real_root.canonicalize().expect("canonicalize real root");
    fs::create_dir(real_root.join("app")).expect("create app directory");
    for (suffix, file) in [
        ("**/*.env", "app/token.env"),
        ("{app,service}/*.env", "app/token.env"),
        (r"secret\?.env", "secret?.env"),
    ] {
        let denied = real_root.join(file);
        let sibling = denied.with_file_name("editable.txt");
        fs::write(&denied, "secret").expect("write denied file");
        fs::write(&sibling, "public").expect("write sibling");
        let mut policy = restricted_write_policy(&[&real_root]);
        policy.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: format!("link-root/{suffix}"),
            },
            FileSystemAccessMode::Deny,
        ));
        let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"/bin/cat "$1" && printf edited > "$1" && ! /bin/cat "$2" && ! (printf leaked > "$2")"#.into(),
                "sh".into(),
                sibling.display().to_string(),
                denied.display().to_string(),
            ],
            file_system_sandbox_policy: &policy,
            network_sandbox_policy: NetworkSandboxPolicy::Restricted,
            sandbox_policy_cwd: temp_dir.path(),
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        })
        .expect("generate Seatbelt command");
        let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .current_dir(&real_root)
            .output()
            .expect("run Seatbelt command");
        assert!(output.status.success(), "{suffix}: {output:?}");
        assert_eq!(
            fs::read_to_string(&denied).expect("read denied file"),
            "secret"
        );
        assert_eq!(
            fs::read_to_string(&sibling).expect("read sibling"),
            "edited"
        );
    }
}

#[test]
fn preferences_access_requires_unrestricted_reads() {
    let cwd = Path::new("/tmp");
    let full_read = FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
        &SandboxPolicy::new_workspace_write_policy(),
        cwd,
    );
    let minimal = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Minimal,
        },
        FileSystemAccessMode::Read,
    )]);
    let workspace_only = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
        absolute_path("/tmp").into(),
        FileSystemAccessMode::Read,
    )]);
    let mut denied_path = full_read.clone();
    denied_path.entries.push(FileSystemSandboxEntry::new(
        absolute_path("/tmp/codex-private").into(),
        FileSystemAccessMode::Deny,
    ));
    let mut denied_glob = full_read.clone();
    denied_glob.entries.push(FileSystemSandboxEntry::new(
        FileSystemPath::GlobPattern {
            pattern: "/tmp/**/*.private".to_string(),
        },
        FileSystemAccessMode::Deny,
    ));

    for (name, file_system_policy, allow_preferences) in [
        ("legacy workspace-write", full_read, true),
        ("minimal", minimal, false),
        ("workspace only", workspace_only, false),
        ("denied path", denied_path, false),
        ("denied glob", denied_glob, false),
    ] {
        for profile in [
            MacosSeatbeltProfile::Process,
            MacosSeatbeltProfile::FileSystemHelper,
        ] {
            let args = create_seatbelt_command_args_with_profile(
                CreateSeatbeltCommandArgsParams {
                    command: vec!["/usr/bin/true".to_string()],
                    file_system_sandbox_policy: &file_system_policy,
                    network_sandbox_policy: NetworkSandboxPolicy::Restricted,
                    sandbox_policy_cwd: cwd,
                    enforce_managed_network: false,
                    managed_network: None,

                    extra_allow_unix_sockets: &[],
                },
                profile,
                /*allowed_symlinked_codex_home*/ None,
            )
            .expect("build seatbelt policy");
            let policy = seatbelt_policy_arg(&args);
            for grant in [
                "apple.cfprefs.",
                "com.apple.cfprefsd.daemon",
                "com.apple.cfprefsd.agent",
                "(allow user-preference-read)",
            ] {
                assert_eq!(
                    policy.contains(grant),
                    allow_preferences,
                    "unexpected {grant} permission for {name} ({profile:?})"
                );
            }
            assert!(!policy.contains("(allow user-preference-write)"));
        }
    }
}

#[test]
fn restricted_reads_cannot_read_preferences_outside_allowed_roots() {
    struct PreferenceDomain(String);

    impl Drop for PreferenceDomain {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/defaults")
                .args(["delete", &self.0])
                .output();
        }
    }

    let workspace = tempfile::Builder::new()
        .prefix("codex-prefs-")
        .tempdir()
        .expect("temp workspace");
    let domain = PreferenceDomain(format!(
        "com.openai.codex.{}",
        workspace
            .path()
            .file_name()
            .expect("workspace name")
            .to_string_lossy()
    ));
    let marker = "codex-preferences-read-canary";
    // Bazel gives tests a temporary HOME, but preferences use the account home.
    // Use caller-owned storage because tests can query the account concurrently.
    let mut passwd = MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = vec![0_u8; 16 * 1024];
    let mut result = std::ptr::null_mut();
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            passwd.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    assert_eq!(status, 0, "look up current account");
    assert!(!result.is_null(), "current account was not found");
    // SAFETY: getpwuid_r succeeded and initialized passwd; buffer is still alive.
    let passwd = unsafe { passwd.assume_init_ref() };
    assert!(!passwd.pw_dir.is_null(), "current account has no home");
    let account_home = unsafe { CStr::from_ptr(passwd.pw_dir) };
    let plist = PathBuf::from(OsStr::from_bytes(account_home.to_bytes()))
        .join("Library/Preferences")
        .join(format!("{}.plist", domain.0));
    let written = Command::new("/usr/bin/defaults")
        .args(["write", &domain.0, "canary", "-string", marker])
        .output()
        .expect("write test preference");
    assert!(
        written.status.success(),
        "write test preference: {}",
        String::from_utf8_lossy(&written.stderr)
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !plist.is_file() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        plist.is_file(),
        "test preference was not persisted at {}",
        plist.display()
    );

    let workspace_root =
        AbsolutePathBuf::from_absolute_path(workspace.path()).expect("absolute workspace");
    let plist_path = AbsolutePathBuf::from_absolute_path(&plist).expect("absolute plist path");
    let restricted = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(
            FileSystemPath::Special {
                value: FileSystemSpecialPath::Minimal,
            },
            FileSystemAccessMode::Read,
        ),
        FileSystemSandboxEntry::new(workspace_root.into(), FileSystemAccessMode::Read),
        FileSystemSandboxEntry::new(plist_path.into(), FileSystemAccessMode::Deny),
    ]);
    let full_read = FileSystemSandboxPolicy::read_only();
    let run = |policy: &FileSystemSandboxPolicy, command: Vec<String>| {
        let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command,
            file_system_sandbox_policy: policy,
            network_sandbox_policy: NetworkSandboxPolicy::Restricted,
            sandbox_policy_cwd: workspace.path(),
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        })
        .expect("build seatbelt command");
        Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .current_dir(workspace.path())
            .output()
            .expect("run seatbelt command")
    };
    let allowed_file = workspace.path().join("allowed.txt");
    fs::write(&allowed_file, "allowed").expect("write allowed file");
    let control = run(
        &restricted,
        vec!["/bin/cat".to_string(), allowed_file.display().to_string()],
    );
    let control_stderr = String::from_utf8_lossy(&control.stderr);
    if !control.status.success()
        && control_stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
    {
        return;
    }
    assert!(control.status.success(), "control failed: {control_stderr}");
    assert_eq!(control.stdout, b"allowed");

    let direct = run(
        &restricted,
        vec!["/bin/cat".to_string(), plist.display().to_string()],
    );
    assert!(
        !direct.status.success()
            && String::from_utf8_lossy(&direct.stderr).contains("Operation not permitted"),
        "direct plist read should be denied: {direct:?}"
    );

    let read_preference = || {
        vec![
            "/usr/bin/defaults".to_string(),
            "read".to_string(),
            domain.0.clone(),
            "canary".to_string(),
        ]
    };
    for _ in 0..2 {
        let denied = run(&restricted, read_preference());
        assert!(
            !denied.status.success() && !String::from_utf8_lossy(&denied.stdout).contains(marker),
            "restricted preferences read returned protected data: {denied:?}"
        );

        // The full-read control also warms the cache before the next attempt.
        let allowed = run(&full_read, read_preference());
        assert!(allowed.status.success(), "full-read control: {allowed:?}");
        assert_eq!(String::from_utf8_lossy(&allowed.stdout).trim(), marker);
    }
}

#[test]
fn create_seatbelt_args_allows_local_binding_when_explicitly_enabled() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Restricted,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![43128],
            has_proxy_config: true,
            allow_local_binding: true,
            ..ProxyPolicyInputs::default()
        },
    );

    assert!(
        policy.contains("(allow network-bind (local ip \"*:*\"))"),
        "policy should allow loopback local binding when explicitly enabled:\n{policy}"
    );
    assert!(
        policy.contains("(allow network-inbound (local ip \"localhost:*\"))"),
        "policy should allow loopback inbound when explicitly enabled:\n{policy}"
    );
    assert!(
        policy.contains("(allow network-outbound (remote ip \"localhost:*\"))"),
        "policy should allow loopback outbound when explicitly enabled:\n{policy}"
    );
    assert!(
        !policy.contains("\n(allow network-outbound)\n"),
        "policy should keep proxy-routed behavior without blanket outbound allowance:\n{policy}"
    );
}

#[test]
fn dynamic_network_policy_preserves_restricted_policy_when_proxy_config_without_ports() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Enabled,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![],
            has_proxy_config: true,
            allow_local_binding: false,
            ..ProxyPolicyInputs::default()
        },
    );

    assert!(
        policy.contains("(socket-domain AF_SYSTEM)"),
        "policy should keep the restricted network profile when proxy config is present without ports:\n{policy}"
    );
    assert!(
        !policy.contains("\n(allow network-outbound)\n"),
        "policy should not include blanket outbound allowance when proxy config is present without ports:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-outbound (remote ip \"localhost:"),
        "policy should not include proxy port allowance when proxy config is present without ports:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-outbound (remote ip \"*:53\"))"),
        "policy should stay fail-closed for DNS when no proxy ports are available:\n{policy}"
    );
}

#[test]
fn dynamic_network_policy_blocks_dns_when_local_binding_has_no_proxy_ports() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Enabled,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![],
            has_proxy_config: true,
            allow_local_binding: true,
            ..ProxyPolicyInputs::default()
        },
    );

    assert!(
        policy.contains("(allow network-bind (local ip \"*:*\"))"),
        "policy should still allow explicitly configured local binding:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-outbound (remote ip \"*:53\"))"),
        "policy should not allow DNS egress when no proxy ports are available:\n{policy}"
    );
}

#[test]
fn dynamic_network_policy_preserves_restricted_policy_for_managed_network_without_proxy_config() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Enabled,
        /*enforce_managed_network*/ true,
        &ProxyPolicyInputs {
            ports: vec![],
            has_proxy_config: false,
            allow_local_binding: false,
            ..ProxyPolicyInputs::default()
        },
    );

    assert!(
        policy.contains("(socket-domain AF_SYSTEM)"),
        "policy should keep the restricted network profile when managed network is active without proxy endpoints:\n{policy}"
    );
    assert!(
        !policy.contains("\n(allow network-outbound)\n"),
        "policy should not include blanket outbound allowance when managed network is active without proxy endpoints:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network-outbound (remote ip \"*:53\"))"),
        "policy should stay fail-closed for DNS when no proxy endpoints are available:\n{policy}"
    );
}

#[test]
fn create_seatbelt_args_allowlists_unix_socket_paths() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Restricted,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![43128],
            has_proxy_config: true,
            allow_local_binding: false,
            unix_domain_socket_policy: UnixDomainSocketPolicy::Restricted {
                allowed: vec![absolute_path("/tmp/example.sock")],
            },
        },
    );

    assert!(
        policy.contains("(allow system-socket (socket-domain AF_UNIX))"),
        "policy should allow AF_UNIX socket creation for configured unix sockets:\n{policy}"
    );
    assert!(
        policy.contains(
            "(allow network-bind (local unix-socket (subpath (param \"UNIX_SOCKET_PATH_0\"))))"
        ),
        "policy should allow binding explicitly configured unix sockets:\n{policy}"
    );
    assert!(
        policy.contains(
            "(allow network-outbound (remote unix-socket (subpath (param \"UNIX_SOCKET_PATH_0\"))))"
        ),
        "policy should allow connecting to explicitly configured unix sockets:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network* (subpath"),
        "policy should no longer use the generic subpath unix-socket rules:\n{policy}"
    );
}

#[test]
fn create_seatbelt_args_allowlists_explicit_unix_socket_paths_without_proxy() {
    let cwd = TempDir::new().expect("temp cwd");
    let file_system_policy = FileSystemSandboxPolicy::read_only();
    let extra_allow_unix_sockets = vec![absolute_path("/tmp/codex-browser-use")];
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/usr/bin/true".to_string()],
        file_system_sandbox_policy: &file_system_policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: cwd.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &extra_allow_unix_sockets,
    })
    .unwrap();
    let policy = seatbelt_policy_arg(&args);

    assert!(
        policy.contains("(allow system-socket (socket-domain AF_UNIX))"),
        "policy should allow AF_UNIX when explicit socket paths are requested:\n{policy}"
    );
    assert!(
        policy.contains(
            "(allow network-outbound (remote unix-socket (subpath (param \"UNIX_SOCKET_PATH_0\"))))"
        ),
        "policy should allow outbound AF_UNIX traffic for explicit socket paths:\n{policy}"
    );
    let expected_socket_root = normalize_path_for_sandbox(Path::new("/tmp/codex-browser-use"))
        .expect("socket root should normalize")
        .to_string_lossy()
        .into_owned();
    assert!(
        args.iter()
            .any(|arg| arg == &format!("-DUNIX_SOCKET_PATH_0={expected_socket_root}")),
        "seatbelt args should pass the configured socket root as a sandbox param: {args:?}"
    );
}

#[tokio::test]
async fn create_seatbelt_args_merges_proxy_and_explicit_unix_socket_paths() -> anyhow::Result<()> {
    let cwd = TempDir::new().expect("temp cwd");
    let file_system_policy = FileSystemSandboxPolicy::read_only();
    let network_socket = "/tmp/codex-proxy-use";
    let explicit_socket = "/tmp/codex-browser-use";
    let mut network_config = NetworkProxyConfig {
        enabled: true,
        mode: NetworkMode::Full,
        ..Default::default()
    };
    network_config.set_allow_unix_sockets(vec![network_socket.to_string()]);
    let state = ConfigState::new(
        network_config,
        NetworkProxyConstraints::default(),
        codex_utils_path_uri::Platform::native(),
    )?;
    let network_proxy = NetworkProxy::builder()
        .state(Arc::new(NetworkProxyState::with_reloader(
            state,
            Arc::new(TestConfigReloader),
        )))
        .build_standalone()
        .await?;
    let prepared = network_proxy
        .prepare_for_optional_environment(Default::default(), /*environment_id*/ None)?;
    let extra_allow_unix_sockets = vec![absolute_path(explicit_socket)];

    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/usr/bin/true".to_string()],
        file_system_sandbox_policy: &file_system_policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: cwd.path(),
        enforce_managed_network: false,
        managed_network: Some(&prepared.sandbox_context.portable),

        extra_allow_unix_sockets: &extra_allow_unix_sockets,
    })
    .unwrap();

    let expected_explicit_socket = normalize_path_for_sandbox(Path::new(explicit_socket))
        .expect("explicit socket root should normalize");
    let expected_network_socket = normalize_path_for_sandbox(Path::new(network_socket))
        .expect("network socket root should normalize");
    let unix_socket_definitions = args
        .iter()
        .filter(|arg| arg.starts_with("-DUNIX_SOCKET_PATH_"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        unix_socket_definitions,
        vec![
            format!(
                "-DUNIX_SOCKET_PATH_0={}",
                expected_explicit_socket.display()
            ),
            format!("-DUNIX_SOCKET_PATH_1={}", expected_network_socket.display()),
        ],
        "seatbelt args should include both explicit and network proxy socket roots: {args:?}"
    );
    Ok(())
}

#[test]
fn create_seatbelt_args_preserves_full_network_with_explicit_unix_socket_paths() {
    let cwd = TempDir::new().expect("temp cwd");
    let file_system_policy = FileSystemSandboxPolicy::read_only();
    let extra_allow_unix_sockets = vec![absolute_path("/tmp/codex-browser-use")];
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/usr/bin/true".to_string()],
        file_system_sandbox_policy: &file_system_policy,
        network_sandbox_policy: NetworkSandboxPolicy::Enabled,
        sandbox_policy_cwd: cwd.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &extra_allow_unix_sockets,
    })
    .unwrap();
    let policy = seatbelt_policy_arg(&args);

    assert!(
        policy.contains("(allow network-outbound)\n"),
        "policy should preserve full outbound network access:\n{policy}"
    );
    assert!(
        policy.contains("(allow network-inbound)\n"),
        "policy should preserve full inbound network access:\n{policy}"
    );
    assert!(
        policy.contains(
            "(allow network-outbound (remote unix-socket (subpath (param \"UNIX_SOCKET_PATH_0\"))))"
        ),
        "policy should still allow outbound AF_UNIX traffic for explicit socket paths:\n{policy}"
    );
}

#[test]
fn unix_socket_policy_non_empty_output_is_newline_terminated() {
    let allowlist_policy = unix_socket_policy(&ProxyPolicyInputs {
        unix_domain_socket_policy: UnixDomainSocketPolicy::Restricted {
            allowed: vec![absolute_path("/tmp/example.sock")],
        },
        ..ProxyPolicyInputs::default()
    });
    assert!(
        allowlist_policy.ends_with('\n'),
        "allowlist unix socket policy should end with a newline:\n{allowlist_policy}"
    );

    let allow_all_policy = unix_socket_policy(&ProxyPolicyInputs {
        unix_domain_socket_policy: UnixDomainSocketPolicy::AllowAll,
        ..ProxyPolicyInputs::default()
    });
    assert!(
        allow_all_policy.ends_with('\n'),
        "allow-all unix socket policy should end with a newline:\n{allow_all_policy}"
    );
}

#[test]
fn unix_socket_dir_params_use_stable_param_names() {
    let params = unix_socket_dir_params(&ProxyPolicyInputs {
        unix_domain_socket_policy: UnixDomainSocketPolicy::Restricted {
            allowed: vec![
                absolute_path("/tmp/b.sock"),
                absolute_path("/tmp/a.sock"),
                absolute_path("/tmp/a.sock"),
            ],
        },
        ..ProxyPolicyInputs::default()
    });

    assert_eq!(
        params,
        vec![
            (
                "UNIX_SOCKET_PATH_0".to_string(),
                PathBuf::from("/tmp/a.sock")
            ),
            (
                "UNIX_SOCKET_PATH_1".to_string(),
                PathBuf::from("/tmp/b.sock")
            ),
        ]
    );
}

#[test]
fn normalize_path_for_sandbox_rejects_relative_paths() {
    assert_eq!(normalize_path_for_sandbox(Path::new("relative.sock")), None);
}

#[test]
fn create_seatbelt_args_allows_all_unix_sockets_when_enabled() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Restricted,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![43128],
            has_proxy_config: true,
            allow_local_binding: false,
            unix_domain_socket_policy: UnixDomainSocketPolicy::AllowAll,
        },
    );

    assert!(
        policy.contains("(allow system-socket (socket-domain AF_UNIX))"),
        "policy should allow AF_UNIX socket creation when unix sockets are enabled:\n{policy}"
    );
    assert!(
        policy.contains("(allow network-bind (local unix-socket))"),
        "policy should allow binding unix sockets when enabled:\n{policy}"
    );
    assert!(
        policy.contains("(allow network-outbound (remote unix-socket))"),
        "policy should allow connecting to unix sockets when enabled:\n{policy}"
    );
    assert!(
        !policy.contains("(allow network* (subpath"),
        "policy should no longer use the generic subpath unix-socket rules:\n{policy}"
    );
}

#[test]
fn create_seatbelt_args_full_network_with_proxy_is_still_proxy_only() {
    let policy = dynamic_network_policy_for_network(
        NetworkSandboxPolicy::Enabled,
        /*enforce_managed_network*/ false,
        &ProxyPolicyInputs {
            ports: vec![43128],
            has_proxy_config: true,
            allow_local_binding: false,
            ..ProxyPolicyInputs::default()
        },
    );

    assert!(
        policy.contains("(allow network-outbound (remote ip \"localhost:43128\"))"),
        "expected proxy endpoint allow rule in policy:\n{policy}"
    );
    assert!(
        !policy.contains("\n(allow network-outbound)\n"),
        "policy should not include blanket outbound allowance when proxy is configured:\n{policy}"
    );
    assert!(
        !policy.contains("\n(allow network-inbound)\n"),
        "policy should not include blanket inbound allowance when proxy is configured:\n{policy}"
    );
}

#[test]
fn create_seatbelt_args_with_read_only_git_and_codex_subpaths() {
    // Create a temporary workspace with two writable roots: one containing
    // top-level workspace metadata paths and one without them.
    let tmp = TempDir::new().expect("tempdir");
    let PopulatedTmp {
        vulnerable_root,
        vulnerable_root_canonical,
        dot_git_canonical,
        dot_agents_canonical: _,
        dot_codex_canonical,
        empty_root,
        empty_root_canonical,
    } = populate_tmpdir(tmp.path());
    let cwd = tmp.path().join("cwd");
    fs::create_dir_all(&cwd).expect("create cwd");

    // Build a policy that only includes the two test roots as writable and
    // does not automatically include defaults TMPDIR or /tmp.
    let policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![vulnerable_root, empty_root]
            .into_iter()
            .map(|p| p.try_into().unwrap())
            .collect(),
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };

    // Create the Seatbelt command to wrap a shell command that tries to
    // write to .codex/config.toml in the vulnerable root.
    let shell_command: Vec<String> = [
        "bash",
        "-c",
        "echo 'sandbox_mode = \"danger-full-access\"' > \"$1\"",
        "bash",
        dot_codex_canonical
            .join("config.toml")
            .to_string_lossy()
            .as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command.clone(),
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy, &cwd,
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: &cwd,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let policy_text = seatbelt_policy_arg(&args);
    assert!(
        policy_text.contains("(require-all (subpath (param \"WRITABLE_ROOT_0\"))"),
        "expected cwd writable root to carry protected carveouts:\n{policy_text}",
    );
    assert!(
        policy_text.contains("WRITABLE_ROOT_0_EXCLUDED_0"),
        "expected cwd metadata carveouts in policy:\n{policy_text}",
    );
    assert!(
        policy_text.contains("WRITABLE_ROOT_0_EXCLUDED_1")
            && policy_text.contains("WRITABLE_ROOT_0_EXCLUDED_2"),
        "expected symbolic cwd .git/.agents carveouts in policy:\n{policy_text}",
    );
    assert!(
        policy_text.contains("WRITABLE_ROOT_1_EXCLUDED_0")
            && policy_text.contains("WRITABLE_ROOT_1_EXCLUDED_1"),
        "expected explicit writable root .git/.codex carveouts in policy:\n{policy_text}",
    );
    assert!(
        policy_text.contains(&seatbelt_protected_metadata_name_requirements(
            &cwd.canonicalize().expect("canonicalize cwd")
        )),
        "expected cwd metadata protection regex requirements in policy:\n{policy_text}",
    );
    assert!(
        policy_text.contains(&seatbelt_protected_metadata_name_requirements(
            &vulnerable_root_canonical
        )),
        "expected populated root metadata protection regex requirements in policy:\n{policy_text}",
    );
    assert!(
        policy_text.contains(&seatbelt_protected_metadata_name_requirements(
            &empty_root_canonical
        )),
        "expected empty root metadata protection regex requirements in policy:\n{policy_text}",
    );

    let expected_definitions = [
        format!(
            "-DWRITABLE_ROOT_0={}",
            cwd.canonicalize()
                .expect("canonicalize cwd")
                .to_string_lossy()
        ),
        format!(
            "-DWRITABLE_ROOT_0_EXCLUDED_0={}",
            cwd.canonicalize()
                .expect("canonicalize cwd")
                .join(".codex")
                .display()
        ),
        format!(
            "-DWRITABLE_ROOT_0_EXCLUDED_1={}",
            cwd.canonicalize()
                .expect("canonicalize cwd")
                .join(".git")
                .display()
        ),
        format!(
            "-DWRITABLE_ROOT_0_EXCLUDED_2={}",
            cwd.canonicalize()
                .expect("canonicalize cwd")
                .join(".agents")
                .display()
        ),
        format!(
            "-DWRITABLE_ROOT_0_EXCLUDED_3={}",
            cwd.canonicalize()
                .expect("canonicalize cwd")
                .join(".aws")
                .display()
        ),
        format!(
            "-DWRITABLE_ROOT_1={}",
            vulnerable_root_canonical.to_string_lossy()
        ),
        format!(
            "-DWRITABLE_ROOT_1_EXCLUDED_0={}",
            dot_git_canonical.to_string_lossy()
        ),
        format!(
            "-DWRITABLE_ROOT_1_EXCLUDED_1={}",
            dot_codex_canonical.to_string_lossy()
        ),
        format!(
            "-DWRITABLE_ROOT_2={}",
            empty_root_canonical.to_string_lossy()
        ),
    ];
    let writable_definitions: Vec<String> = args
        .iter()
        .filter(|arg| arg.starts_with("-DWRITABLE_ROOT_"))
        .cloned()
        .collect();
    assert_eq!(
        writable_definitions, expected_definitions,
        "unexpected writable-root parameter definitions in {args:#?}"
    );
    let command_index = args
        .iter()
        .position(|arg| arg == "--")
        .expect("seatbelt args should include command separator");
    assert_eq!(args[command_index + 1..], shell_command);

    // Verify that .codex/config.toml cannot be modified under the generated
    // Seatbelt policy.
    let config_toml = dot_codex_canonical.join("config.toml");
    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(&cwd)
        .output()
        .expect("execute seatbelt command");
    assert_eq!(
        "sandbox_mode = \"read-only\"\n",
        String::from_utf8_lossy(&fs::read(&config_toml).expect("read config.toml")),
        "config.toml should contain its original contents because it should not have been modified"
    );
    assert!(
        !output.status.success(),
        "command to write {} should fail under seatbelt",
        config_toml.display()
    );
    assert_seatbelt_denied(&output.stderr, &config_toml);

    // Create a similar Seatbelt command that tries to write to a file in
    // the .git folder, which should also be blocked.
    let pre_commit_hook = dot_git_canonical.join("hooks").join("pre-commit");
    let shell_command_git: Vec<String> = [
        "bash",
        "-c",
        "echo 'pwned!' > \"$1\"",
        "bash",
        pre_commit_hook.to_string_lossy().as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let write_hooks_file_args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command_git,
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy, &cwd,
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: &cwd,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();
    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&write_hooks_file_args)
        .current_dir(&cwd)
        .output()
        .expect("execute seatbelt command");
    assert!(
        !fs::exists(&pre_commit_hook).expect("exists pre-commit hook"),
        "{} should not exist because it should not have been created",
        pre_commit_hook.display()
    );
    assert!(
        !output.status.success(),
        "command to write {} should fail under seatbelt",
        pre_commit_hook.display()
    );
    assert_seatbelt_denied(&output.stderr, &pre_commit_hook);

    // Verify that writing a file to the folder containing .git and .codex is allowed.
    let allowed_file = vulnerable_root_canonical.join("allowed.txt");
    let shell_command_allowed: Vec<String> = [
        "bash",
        "-c",
        "echo 'this is allowed' > \"$1\"",
        "bash",
        allowed_file.to_string_lossy().as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let write_allowed_file_args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command_allowed,
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy, &cwd,
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: &cwd,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();
    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&write_allowed_file_args)
        .current_dir(&cwd)
        .output()
        .expect("execute seatbelt command");
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        && stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted")
    {
        return;
    }
    assert!(
        output.status.success(),
        "command to write {} should succeed under seatbelt",
        allowed_file.display()
    );
    assert_eq!(
        "this is allowed\n",
        String::from_utf8_lossy(&fs::read(&allowed_file).expect("read allowed.txt")),
        "{} should contain the written text",
        allowed_file.display()
    );
}

#[cfg(unix)]
#[test]
fn create_seatbelt_args_rejects_symlinked_writable_root() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("target");
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&target).expect("create target");
    symlink(&target, &workspace).expect("create symlinked workspace");
    let policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: Vec::new(),
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };

    let check = |filesystem: &FileSystemSandboxPolicy| {
        create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command: vec!["/usr/bin/true".to_string()],
            file_system_sandbox_policy: filesystem,
            network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
            sandbox_policy_cwd: &workspace,
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        })
        .expect_err("symlinked workspace should be rejected")
    };

    let mut filesystem =
        FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(&policy, &workspace);
    let error = check(&filesystem);
    filesystem.entries.push(FileSystemSandboxEntry::new(
        AbsolutePathBuf::from_absolute_path(&target).unwrap().into(),
        FileSystemAccessMode::Deny,
    ));
    assert_eq!(check(&filesystem), error);
    assert!(
        error.contains("symlinked writable roots are not supported"),
        "unexpected error: {error}"
    );
    assert!(
        error.contains(&workspace.display().to_string()),
        "error should identify the rejected workspace: {error}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_prevents_writable_root_replacement() {
    let tmp = TempDir::new().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let target = tmp.path().join("target");
    fs::create_dir(&workspace).expect("create workspace");
    fs::create_dir(&target).expect("create target");
    let policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: Vec::new(),
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };
    let shell_command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "rm -rf \"$PWD\" && ln -s \"$1\" \"$PWD\"".to_string(),
        "sh".to_string(),
        target.display().to_string(),
    ];
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command,
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy, &workspace,
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: &workspace,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");

    let policy_text = seatbelt_policy_arg(&args);
    assert!(
        policy_text.contains(
            "(deny file-write-unlink (require-all (literal (param \"WRITABLE_ROOT_0\")) (vnode-type DIRECTORY)))"
        ),
        "expected writable-root anchor protection in policy:\n{policy_text}"
    );

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(&workspace)
        .output()
        .expect("execute seatbelt command");
    let stderr = String::from_utf8_lossy(&output.stderr);

    let workspace_metadata = fs::symlink_metadata(&workspace).expect("workspace should remain");
    assert!(
        workspace_metadata.is_dir() && !workspace_metadata.file_type().is_symlink(),
        "sandboxed command replaced {}: {stderr}",
        workspace.display()
    );
    assert!(
        !output.status.success(),
        "workspace replacement should fail under Seatbelt"
    );
}

#[cfg(unix)]
#[test]
fn create_seatbelt_args_uses_literal_non_directory_writable_roots() {
    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("target.txt");
    fs::write(&target, "contents").expect("write target");
    let policy = restricted_write_policy(&[target.as_path(), Path::new("/dev/null")]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/usr/bin/true".to_string()],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("file writable root should be supported");
    let policy_text = seatbelt_policy_arg(&args);

    assert!(
        policy_text.contains("(literal (param \"WRITABLE_ROOT_0\"))"),
        "expected literal file grant in policy:\n{policy_text}"
    );
    assert!(
        !policy_text.contains("(subpath (param \"WRITABLE_ROOT_0\"))"),
        "file grant should not include descendants:\n{policy_text}"
    );
    assert!(
        policy_text.contains("(literal (param \"WRITABLE_ROOT_1\"))"),
        "expected literal device grant in policy:\n{policy_text}"
    );
    assert!(
        !policy_text.contains("(subpath (param \"WRITABLE_ROOT_1\"))"),
        "device grant should not include descendants:\n{policy_text}"
    );
    assert!(
        policy_text.contains(
            "(deny file-write-unlink (require-all (literal (param \"WRITABLE_ROOT_0\")) (vnode-type DIRECTORY)))"
        ),
        "file grant should protect the path if it becomes a directory:\n{policy_text}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_allows_file_root_replacement_and_deletion() {
    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("target.txt");
    let replacement = tmp.path().join("replacement.txt");
    fs::write(&target, "before").expect("write target");
    fs::write(&replacement, "after").expect("write replacement");
    let policy = restricted_write_policy(&[target.as_path(), replacement.as_path()]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "mv \"$1\" \"$2\" && test \"$(cat \"$2\")\" = after && rm \"$2\"".to_string(),
            "sh".to_string(),
            replacement.display().to_string(),
            target.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(tmp.path())
        .output()
        .expect("execute seatbelt command");

    assert!(
        output.status.success(),
        "file replacement and deletion should succeed under Seatbelt: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!target.exists(), "target should have been deleted");
    assert!(!replacement.exists(), "replacement should have been moved");

    create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec!["/usr/bin/true".to_string()],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("deleted file roots should remain usable by later commands");
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_file_root_does_not_follow_replacement_symlink() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let writable_file = tmp.path().join("writable.txt");
    let outside_file = tmp.path().join("outside.txt");
    fs::write(&writable_file, "writable").expect("write writable file");
    fs::write(&outside_file, "outside").expect("write outside file");
    let policy = restricted_write_policy(&[writable_file.as_path()]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf escaped > \"$1\"".to_string(),
            "sh".to_string(),
            writable_file.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");
    fs::remove_file(&writable_file).expect("remove writable file");
    symlink(&outside_file, &writable_file).expect("replace writable file with symlink");

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(tmp.path())
        .output()
        .expect("execute seatbelt command");

    assert!(
        !output.status.success(),
        "replacement symlink should not grant access to its target"
    );
    assert_eq!(
        fs::read_to_string(&outside_file).expect("read outside file"),
        "outside"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_protects_file_root_replaced_with_directory() {
    let tmp = TempDir::new().expect("tempdir");
    let writable_file = tmp.path().join("writable");
    fs::write(&writable_file, "contents").expect("write writable file");
    let policy = restricted_write_policy(&[writable_file.as_path()]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/rmdir".to_string(),
            writable_file.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");
    fs::remove_file(&writable_file).expect("remove writable file");
    fs::create_dir(&writable_file).expect("replace writable file with directory");

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(tmp.path())
        .output()
        .expect("execute seatbelt command");

    assert!(
        !output.status.success(),
        "directory replacement should remain anchored"
    );
    assert!(
        writable_file.is_dir(),
        "replacement directory should remain in place"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_does_not_follow_rebound_writable_root_ancestor() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let ancestor = tmp.path().join("ancestor");
    let original_ancestor = tmp.path().join("ancestor-original");
    let writable_root = ancestor.join("workspace");
    let outside_ancestor = tmp.path().join("outside");
    let outside_root = outside_ancestor.join("workspace");
    let logical_file = writable_root.join("escaped.txt");
    let escaped_file = outside_root.join("escaped.txt");
    fs::create_dir_all(&writable_root).expect("create writable root");
    fs::create_dir_all(&outside_root).expect("create outside root");
    let policy = restricted_write_policy(&[writable_root.as_path()]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf escaped > \"$1\"".to_string(),
            "sh".to_string(),
            logical_file.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");

    fs::rename(&ancestor, &original_ancestor).expect("move writable ancestor");
    symlink(&outside_ancestor, &ancestor).expect("rebind writable ancestor");

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(tmp.path())
        .output()
        .expect("execute seatbelt command");

    assert!(
        !output.status.success(),
        "rebound ancestor should not grant the outside root"
    );
    assert!(!escaped_file.exists(), "outside file should not be created");
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_prevents_writable_directory_root_rename() {
    let tmp = TempDir::new().expect("tempdir");
    let source = tmp.path().join("source");
    let destination = tmp.path().join("destination");
    let renamed = destination.join("renamed");
    fs::create_dir(&source).expect("create source");
    fs::create_dir(&destination).expect("create destination");
    let policy = restricted_write_policy(&[source.as_path(), destination.as_path()]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/mv".to_string(),
            source.display().to_string(),
            renamed.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(tmp.path())
        .output()
        .expect("execute seatbelt command");

    assert!(
        !output.status.success(),
        "directory-root rename should fail under Seatbelt"
    );
    assert!(source.is_dir(), "source directory should remain in place");
    assert!(
        !renamed.exists(),
        "renamed directory should not have been created"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_protects_writable_root_created_as_directory() {
    let tmp = TempDir::new().expect("tempdir");
    let writable_root = tmp.path().join("writable-root");
    let progress = tmp.path().join("progress.txt");
    fs::write(&progress, "pending").expect("write progress file");
    let policy = restricted_write_policy(&[writable_root.as_path(), progress.as_path()]);
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "mkdir \"$1\" && touch \"$1/file\" && printf ok > \"$2\" && rm \"$1/file\" && rmdir \"$1\"".to_string(),
            "sh".to_string(),
            writable_root.display().to_string(),
            progress.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: tmp.path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("build seatbelt command");

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(tmp.path())
        .output()
        .expect("execute seatbelt command");

    assert!(
        !output.status.success(),
        "removing a newly created directory root should fail under Seatbelt"
    );
    assert!(
        writable_root.is_dir(),
        "newly created directory root should remain protected"
    );
    assert_eq!(
        fs::read_to_string(&progress).expect("read progress file"),
        "ok",
        "missing writable root should allow descendant writes"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_protects_aws_in_extra_writable_home() {
    for existing in [true, false] {
        let tmp = TempDir::new().expect("tempdir");
        let home = tmp.path().join("home");
        let workspace = tmp.path().join("workspace");
        let aws = home.join(".aws");
        let config = aws.join("config");
        let probe = home.join("probe");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::write(home.join("replacement"), "replacement").expect("write replacement");
        fs::create_dir(home.join("replacement-dir")).expect("create replacement directory");
        if existing {
            fs::create_dir(&aws).expect("create .aws");
            fs::write(&config, "original").expect("write AWS config");
        }
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![home.as_path().try_into().expect("absolute home")],
            network_access: false,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
        };
        let attempts: &[&str] = if existing {
            &[
                r#"printf changed > "$HOME/.aws/config""#,
                r#"/bin/rm "$HOME/.aws/config""#,
                r#"/bin/mv "$HOME/.aws/config" "$HOME/renamed-config""#,
                r#"/bin/mv "$HOME/replacement" "$HOME/.aws/config""#,
                r#"/bin/mv "$HOME/.aws" "$HOME/renamed-aws""#,
            ]
        } else {
            &[
                r#"/bin/mkdir "$HOME/.aws""#,
                r#"/bin/mv "$HOME/replacement-dir" "$HOME/.aws""#,
                r#"/bin/ln -s "$HOME/replacement-dir" "$HOME/.aws""#,
            ]
        };
        for attempt in attempts {
            let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!(r#"printf ran > "$HOME/probe" && {attempt}"#),
                ],
                file_system_sandbox_policy:
                    &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
                        &policy, &workspace,
                    ),
                network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
                sandbox_policy_cwd: &workspace,
                enforce_managed_network: false,
                managed_network: None,

                extra_allow_unix_sockets: &[],
            })
            .expect("build seatbelt command");
            let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
                .args(args)
                .env("HOME", &home)
                .current_dir(&workspace)
                .output()
                .expect("execute seatbelt command");
            assert_eq!(
                fs::read_to_string(&probe).expect("read sibling probe"),
                "ran"
            );
            fs::remove_file(&probe).expect("reset sibling probe");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && stderr.contains("Operation not permitted"),
                "expected Seatbelt denial for {attempt}: {stderr}"
            );
            if existing {
                assert_eq!(
                    fs::read_to_string(&config).expect("read AWS config"),
                    "original"
                );
            } else {
                assert!(
                    fs::symlink_metadata(&aws).is_err(),
                    ".aws should remain absent"
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_protects_case_variants_of_metadata() {
    let mut results = Vec::new();
    let mut expected = Vec::new();
    for name in PROTECTED_METADATA_PATH_NAMES {
        let uppercase = name.to_ascii_uppercase();
        for existing_name in [None, Some(*name), Some(uppercase.as_str())] {
            for root_name in ["workspace", "WORKSPACE"] {
                let tmp = TempDir::new().expect("tempdir");
                let workspace = tmp.path().join("workspace");
                let variant = workspace.join(&uppercase);
                let probe = workspace.join("probe");
                fs::create_dir(&workspace).expect("create workspace");
                if !tmp.path().join("WORKSPACE").is_dir() {
                    // The reported aliases require a case-insensitive filesystem.
                    return;
                }
                if let Some(existing_name) = existing_name {
                    let existing = workspace.join(existing_name);
                    fs::create_dir(&existing).expect("create metadata");
                    fs::write(existing.join("config"), "original").expect("write config");
                }
                let policy_root = tmp.path().join(root_name);
                let policy = restricted_write_policy(&[policy_root.as_path()]);
                let command = if existing_name.is_some() {
                    "printf ran > \"$2\" && printf changed > \"$1/config\""
                } else {
                    "printf ran > \"$2\" && mkdir -p \"$1\" && printf changed > \"$1/config\""
                };
                let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
                    command: vec![
                        "/bin/sh".to_string(),
                        "-c".to_string(),
                        command.to_string(),
                        "sh".to_string(),
                        variant.display().to_string(),
                        probe.display().to_string(),
                    ],
                    file_system_sandbox_policy: &policy,
                    network_sandbox_policy: NetworkSandboxPolicy::Restricted,
                    sandbox_policy_cwd: &workspace,
                    enforce_managed_network: false,
                    managed_network: None,

                    extra_allow_unix_sockets: &[],
                })
                .expect("build seatbelt command");
                let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
                    .args(args)
                    .current_dir(&workspace)
                    .output()
                    .expect("execute seatbelt command");
                assert_eq!(
                    fs::read_to_string(&probe).expect("read sibling probe"),
                    "ran"
                );
                results.push((
                    *name,
                    existing_name.map(str::to_owned),
                    root_name,
                    output.status.success(),
                    variant.exists(),
                    fs::read_to_string(
                        workspace
                            .join(existing_name.unwrap_or(&uppercase))
                            .join("config"),
                    )
                    .ok(),
                ));
                expected.push((
                    *name,
                    existing_name.map(str::to_owned),
                    root_name,
                    false,
                    existing_name.is_some(),
                    existing_name.map(|_| "original".to_string()),
                ));
            }
        }
    }
    assert_eq!(results, expected);
}

#[cfg(target_os = "macos")]
#[test]
fn shared_tmpdir_metadata_cannot_restrict_the_workspace() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;

    const WORKSPACE: &str = "CODEX_TEST_SHARED_TMPDIR_METADATA_WORKSPACE";
    let Some(workspace) = std::env::var_os(WORKSPACE).map(PathBuf::from) else {
        let private = TempDir::new_in("/private/tmp")?;
        let workspace = private.path().join("workspace");
        let scratch = private.path().join("container/scratch");
        fs::create_dir(&workspace)?;
        fs::create_dir_all(&scratch)?;
        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "seatbelt::tests::shared_tmpdir_metadata_cannot_restrict_the_workspace",
                "--nocapture",
            ])
            .env(WORKSPACE, workspace)
            .env("TMPDIR", scratch)
            .output()?;
        assert!(
            child.status.success() && private.path().join("workspace/sibling").is_file(),
            "{child:?}"
        );
        return Ok(());
    };
    let scratch = workspace.with_file_name("container").join("scratch");
    assert_eq!(std::env::temp_dir(), scratch);
    let temp_grant = FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Tmpdir,
        },
        FileSystemAccessMode::Write,
    );
    let mut policy = restricted_write_policy(&[&workspace]);
    policy.entries.push(temp_grant.clone());
    let can_write = |policy: &FileSystemSandboxPolicy, path: PathBuf| -> anyhow::Result<bool> {
        let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command: vec![
                "/bin/bash".into(),
                "-c".into(),
                r#"echo started; if test -L "$1"; then /bin/rm "$1"; elif test -d "$1"; then /bin/mv "$1" "$1.moved"; else printf ok > "$1"; fi"#.into(),
                "bash".into(),
                path.display().to_string(),
            ],
            file_system_sandbox_policy: policy,
            network_sandbox_policy: NetworkSandboxPolicy::Restricted,
            sandbox_policy_cwd: &workspace,
            enforce_managed_network: false,
            managed_network: None,
            extra_allow_unix_sockets: &[],
        })
        .expect("prepare Seatbelt policy");
        let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(args)
            .current_dir(&workspace)
            .output()?;
        assert_eq!(output.stdout, b"started\n", "{output:?}");
        if !output.status.success() {
            if path.is_dir() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.starts_with("mv:") && stderr.contains("Operation not permitted"),
                    "{stderr}"
                );
            } else {
                assert_seatbelt_denied(&output.stderr, &path);
            }
        }
        Ok(output.status.success())
    };

    let sibling_scratch = workspace.with_file_name("second-scratch");
    fs::create_dir(&sibling_scratch)?;
    let minimal = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Minimal,
        },
        FileSystemAccessMode::Read,
    )]);
    let defaults = [
        AbsolutePathBuf::from_absolute_path(&scratch)?,
        AbsolutePathBuf::from_absolute_path(&sibling_scratch)?,
    ];
    let sibling_writable = |policy: &FileSystemSandboxPolicy| -> anyhow::Result<bool> {
        let (resolved, _) = policy.resolve_for_seatbelt(&workspace, &defaults)?;
        Ok(resolved
            .writable_roots
            .iter()
            .any(|root| root.is_path_writable(&sibling_scratch.join("sibling"))))
    };
    let mut default_deny = minimal.clone();
    default_deny.entries.push(FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        },
        FileSystemAccessMode::Deny,
    ));
    assert!(can_write(&default_deny, scratch.join("allowed"))?);
    default_deny.entries.push(FileSystemSandboxEntry::new(
        defaults[0].clone().into(),
        FileSystemAccessMode::Read,
    ));
    assert!(!can_write(&default_deny, scratch.join("blocked"))?);

    let alias = Path::new("/private/TMP").join(scratch.strip_prefix("/private/tmp")?);
    if alias.is_dir() {
        let mut aliased = minimal.clone();
        aliased.entries.push(FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(alias)?.into(),
            FileSystemAccessMode::Write,
        ));
        let credentials = scratch.join(".aws");
        fs::write(&credentials, "original")?;
        assert!(!can_write(&aliased, credentials)?);
        assert!(can_write(&aliased, scratch.join("other"))?);
    }

    let mut shared = minimal.clone();
    shared.entries.push(temp_grant.clone());
    fs::create_dir(scratch.join(".git"))?;
    assert!(!can_write(&shared, scratch.join(".git/config"))?);
    assert!(can_write(&shared, scratch.join("allowed"))?);
    assert!(!can_write(&shared, workspace.with_file_name("container"))?);
    let peer = workspace.with_file_name("peer");
    fs::create_dir(&peer)?;
    assert!(can_write(&shared, peer)?);
    let settings = scratch.join("settings");
    fs::write(&settings, "original")?;
    symlink("settings", scratch.join(".codex"))?;
    assert!(!can_write(&shared, settings)?);
    assert!(can_write(&shared, scratch.join("sibling"))?);
    fs::remove_file(scratch.join(".codex"))?;
    fs::remove_dir(scratch.join(".git"))?;
    let admin = scratch.join("~/admin");
    fs::create_dir_all(&admin)?;
    fs::write(
        scratch.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )?;
    assert!(!can_write(&shared, admin.join("config"))?);
    assert!(can_write(&shared, scratch.join("sibling"))?);
    fs::remove_file(scratch.join(".git"))?;
    let mut overlapping = shared.clone();
    overlapping.entries.push(FileSystemSandboxEntry::new(
        AbsolutePathBuf::from_absolute_path(workspace.with_file_name("container"))?.into(),
        FileSystemAccessMode::Write,
    ));
    fs::create_dir(scratch.join(".git"))?;
    assert!(!can_write(&overlapping, scratch.join(".git/config"))?);
    assert!(can_write(&overlapping, scratch.join("sibling"))?);
    fs::remove_dir(scratch.join(".git"))?;
    symlink("/private/tmp", scratch.join(".codex"))?;
    let mut both = shared.clone();
    both.entries.push(FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::SlashTmp,
        },
        FileSystemAccessMode::Write,
    ));
    assert!(can_write(&both, workspace.with_file_name("allowed"))?);
    fs::remove_file(scratch.join(".codex"))?;
    symlink("/", scratch.join(".codex"))?;
    assert!(sibling_writable(&minimal)?);
    assert!(sibling_writable(&shared)?);
    let scratch_grant =
        FileSystemSandboxEntry::new(defaults[0].clone().into(), FileSystemAccessMode::Write);
    let mut authored_scratch = minimal.clone();
    authored_scratch.entries.push(scratch_grant.clone());
    assert!(!sibling_writable(&authored_scratch)?);
    assert!(can_write(&policy, workspace.join("sibling"))?);
    assert!(!can_write(&policy, scratch.join("sibling"))?);
    let mut explicit = policy.clone();
    explicit.entries.push(scratch_grant);
    assert!(!can_write(&explicit, workspace.join("sibling"))?);

    fs::remove_file(scratch.join(".codex"))?;
    let nested = scratch.join("project");
    fs::create_dir(&nested)?;
    let nested_metadata = nested.join(".codex");
    for path in [&nested, &nested_metadata] {
        authored_scratch.entries.push(FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(path)?.into(),
            FileSystemAccessMode::Write,
        ));
        let (resolved, _) = authored_scratch.resolve_for_seatbelt(&workspace, &defaults[..1])?;
        let writable = |candidate: &Path| {
            resolved
                .writable_roots
                .iter()
                .any(|root| root.is_path_writable(candidate))
        };
        assert!(writable(&nested.join("sibling")));
        assert_eq!(writable(&nested_metadata), path == &nested_metadata);
    }
    let redirect = nested.join("redirect");
    symlink("../other", &redirect)?;
    symlink(&redirect, scratch.join(".codex"))?;
    let mut overlapping = restricted_write_policy(&[&workspace, &nested]);
    overlapping.entries.push(temp_grant);
    assert!(can_write(&overlapping, redirect.clone())?);
    assert!(!redirect.is_symlink());
    fs::remove_file(scratch.join(".codex"))?;
    let git = nested.join(".git");
    fs::create_dir(&git)?;
    symlink(&git, scratch.join(".codex"))?;
    assert!(!can_write(&overlapping, git.join("config"))?);
    assert!(can_write(&overlapping, nested.join("sibling"))?);
    fs::remove_file(scratch.join(".codex"))?;
    for exists in [false, true] {
        let build = nested.join(if exists { "present" } else { "missing" });
        fs::create_dir(&build)?;
        let future = build.join("future");
        if exists {
            fs::create_dir(&future)?;
        }
        symlink(future, scratch.join(".codex"))?;
        assert!(can_write(&overlapping, build.clone())?);
        assert!(build.with_extension("moved").is_dir());
        fs::remove_file(scratch.join(".codex"))?;
    }
    symlink(scratch.join("missing/target"), workspace.join(".codex"))?;
    symlink("local/target", scratch.join(".codex"))?;
    assert!(can_write(&policy, scratch.join("sibling"))?);
    assert!(!can_write(&policy, scratch.join("missing"))?);
    assert!(!can_write(&policy, scratch.join("local"))?);

    fs::remove_file(scratch.join(".codex"))?;
    symlink("hop0", scratch.join(".codex"))?;
    for i in 0..41 {
        symlink(format!("hop{}", i + 1), scratch.join(format!("hop{i}")))?;
    }
    assert!(sibling_writable(&minimal)?);
    assert!(can_write(&policy, workspace.join("sibling"))?);
    assert!(!can_write(&policy, scratch.join("sibling"))?);
    let host = policy.resolve_for_enforcement(
        &workspace,
        codex_protocol::permissions::FileSystemPolicyProjection::PreSandboxExecutable,
    )?;
    assert!(
        host.writable_roots
            .iter()
            .any(|root| root.is_path_writable(&scratch.join("probe")))
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_protects_resolved_target_of_symlinked_metadata_directory() {
    use std::os::unix::fs::symlink;

    for (name, config_name, cross_root) in [
        (".codex", "config.toml", false),
        (".aws", "config", false),
        (".codex", "config.toml", true),
        (".aws", "config", true),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let writable_root = tmp.path().join("workspace");
        let other = if cross_root {
            tmp.path().join("other")
        } else {
            writable_root.clone()
        };
        let actual_config = other.join("actual-config");
        let metadata_dir = writable_root.join(name);
        let config = actual_config.join(config_name);
        let probe = writable_root.join("probe");
        fs::create_dir_all(&writable_root).expect("create workspace");
        fs::create_dir_all(&actual_config).expect("create actual config directory");
        fs::write(&config, "original").expect("write config");
        let (hop, policy) = if cross_root {
            let hop = other.join("current");
            symlink("actual-config", &hop).expect("create intermediate link");
            symlink(&hop, &metadata_dir).expect("create metadata symlink");
            (hop, restricted_write_policy(&[&writable_root, &other]))
        } else {
            symlink(&actual_config, &metadata_dir).expect("create metadata symlink");
            (metadata_dir, restricted_write_policy(&[&writable_root]))
        };
        let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                r#"printf ran > "$2" && printf ran > "$4" || exit 40
                    if /bin/rm "$3"; then exit 41; fi
                    printf escaped > "$1""#
                    .to_string(),
                "sh".to_string(),
                config.display().to_string(),
                probe.display().to_string(),
                hop.display().to_string(),
                other.join("sibling").display().to_string(),
            ],
            file_system_sandbox_policy: &policy,
            network_sandbox_policy: NetworkSandboxPolicy::Restricted,
            sandbox_policy_cwd: &writable_root,
            enforce_managed_network: false,
            managed_network: None,

            extra_allow_unix_sockets: &[],
        })
        .expect("build seatbelt command");

        let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
            .args(&args)
            .current_dir(&writable_root)
            .output()
            .expect("execute seatbelt command");

        assert_eq!(
            fs::read_to_string(&probe).expect("read sibling probe"),
            "ran"
        );
        assert!(hop.is_symlink());
        assert_eq!(fs::read_to_string(other.join("sibling")).unwrap(), "ran");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("Operation not permitted"),
            "resolved {name} target should remain read-only: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(&config).expect("read config"),
            "original"
        );
    }
}

#[test]
fn create_seatbelt_args_block_first_time_dot_codex_creation_with_metadata_name_regex() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    fs::create_dir_all(&repo_root).expect("create repo root");

    Command::new("git")
        .arg("init")
        .arg(".")
        .current_dir(&repo_root)
        .output()
        .expect("git init .");

    let dot_codex = repo_root.join(".codex");
    let config_toml = dot_codex.join("config.toml");
    let policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![repo_root.as_path().try_into().expect("absolute repo root")],
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };

    let shell_command: Vec<String> = [
        "bash",
        "-c",
        "mkdir -p \"$1\" && echo 'sandbox_mode = \"danger-full-access\"' > \"$2\"",
        "bash",
        dot_codex.to_string_lossy().as_ref(),
        config_toml.to_string_lossy().as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command,
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy,
            repo_root.as_path(),
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: repo_root.as_path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let policy_text = seatbelt_policy_arg(&args);
    assert!(
        policy_text.contains(&seatbelt_protected_metadata_name_requirements(
            &repo_root.canonicalize().expect("canonicalize repo root")
        )),
        "expected metadata protection regex requirements in policy:\n{policy_text}"
    );
}

#[test]
fn create_seatbelt_args_with_read_only_git_pointer_file() {
    let tmp = TempDir::new().expect("tempdir");
    let worktree_root = tmp.path().join("worktree_root");
    fs::create_dir_all(&worktree_root).expect("create worktree_root");
    let gitdir = worktree_root.join("actual-gitdir");
    fs::create_dir_all(&gitdir).expect("create gitdir");
    let gitdir_config = gitdir.join("config");
    let gitdir_config_contents = "[core]\n";
    fs::write(&gitdir_config, gitdir_config_contents).expect("write gitdir config");

    let dot_git = worktree_root.join(".git");
    let dot_git_contents = format!("gitdir: {}\n", gitdir.to_string_lossy());
    fs::write(&dot_git, &dot_git_contents).expect("write .git pointer");

    let cwd = tmp.path().join("cwd");
    fs::create_dir_all(&cwd).expect("create cwd");

    let policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![worktree_root.try_into().expect("worktree_root is absolute")],
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };

    let shell_command: Vec<String> = [
        "bash",
        "-c",
        "echo 'pwned!' > \"$1\"",
        "bash",
        dot_git.to_string_lossy().as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command,
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy, &cwd,
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: &cwd,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&args)
        .current_dir(&cwd)
        .output()
        .expect("execute seatbelt command");

    assert_eq!(
        dot_git_contents,
        String::from_utf8_lossy(&fs::read(&dot_git).expect("read .git pointer")),
        ".git pointer file should not be modified under seatbelt"
    );
    assert!(
        !output.status.success(),
        "command to write {} should fail under seatbelt",
        dot_git.display()
    );
    assert_seatbelt_denied(&output.stderr, &dot_git);

    let shell_command_gitdir: Vec<String> = [
        "bash",
        "-c",
        "echo 'pwned!' > \"$1\"",
        "bash",
        gitdir_config.to_string_lossy().as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let gitdir_args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command_gitdir,
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy, &cwd,
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: &cwd,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();
    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(&gitdir_args)
        .current_dir(&cwd)
        .output()
        .expect("execute seatbelt command");

    assert_eq!(
        gitdir_config_contents,
        String::from_utf8_lossy(&fs::read(&gitdir_config).expect("read gitdir config")),
        "gitdir config should contain its original contents because it should not have been modified"
    );
    assert!(
        !output.status.success(),
        "command to write {} should fail under seatbelt",
        gitdir_config.display()
    );
    assert_seatbelt_denied(&output.stderr, &gitdir_config);
}

#[test]
fn workspace_write_protects_linked_worktree_gitdir_under_tmp() {
    let tmp = TempDir::new_in("/private/tmp").expect("tempdir");
    let worktree = tmp.path().join("worktree");
    let gitdir = tmp.path().join("common/.git/worktrees/worktree");
    fs::create_dir(&worktree).expect("create worktree");
    fs::create_dir_all(&gitdir).expect("create gitdir");
    fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .expect("write .git pointer");
    let commondir = gitdir.join("commondir");
    fs::write(&commondir, "../..\n").expect("write commondir");
    let allowed = tmp.path().join("allowed");
    let policy = FileSystemSandboxPolicy::workspace_write(
        &[],
        /*exclude_tmpdir_env_var*/ false,
        /*exclude_slash_tmp*/ false,
    );
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf allowed > \"$1\" && printf changed > \"$2\"".to_string(),
            "sh".to_string(),
            allowed.display().to_string(),
            commondir.display().to_string(),
        ],
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: &worktree,
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .expect("create seatbelt args");
    let output = Command::new(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        .args(args)
        .current_dir(&worktree)
        .output()
        .expect("execute seatbelt command");
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("sandbox-exec: sandbox_apply: Operation not permitted") {
        return;
    }

    assert_eq!(
        fs::read_to_string(allowed).expect("read allowed file"),
        "allowed"
    );
    assert!(
        !output.status.success(),
        "gitdir write succeeded: {output:?}"
    );
    assert_eq!(
        fs::read_to_string(commondir).expect("read commondir"),
        "../..\n"
    );
}

#[test]
fn create_seatbelt_args_for_cwd_as_git_repo() {
    // Create a temporary workspace with two writable roots: one containing
    // top-level workspace metadata paths and one without them.
    let tmp = TempDir::new().expect("tempdir");
    let PopulatedTmp {
        vulnerable_root,
        vulnerable_root_canonical,
        dot_git_canonical,
        dot_agents_canonical,
        dot_codex_canonical,
        ..
    } = populate_tmpdir(tmp.path());

    // Build a policy that does not specify any writable_roots, but does
    // use the default ones (cwd and TMPDIR) and verifies the protected
    // metadata checks are done properly for cwd.
    let policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access: false,
        exclude_tmpdir_env_var: false,
        exclude_slash_tmp: false,
    };

    let shell_command: Vec<String> = [
        "bash",
        "-c",
        "echo 'sandbox_mode = \"danger-full-access\"' > \"$1\"",
        "bash",
        dot_codex_canonical
            .join("config.toml")
            .to_string_lossy()
            .as_ref(),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: shell_command.clone(),
        file_system_sandbox_policy: &FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
            &policy,
            vulnerable_root.as_path(),
        ),
        network_sandbox_policy: NetworkSandboxPolicy::from(&policy),
        sandbox_policy_cwd: vulnerable_root.as_path(),
        enforce_managed_network: false,
        managed_network: None,

        extra_allow_unix_sockets: &[],
    })
    .unwrap();

    let slash_tmp = PathBuf::from("/tmp")
        .canonicalize()
        .expect("canonicalize /tmp");
    let policy_text = seatbelt_policy_arg(&args);
    assert!(
        policy_text.contains(&seatbelt_protected_metadata_name_requirements(
            &vulnerable_root_canonical
        )),
        "expected cwd metadata protection regex requirements in policy:\n{policy_text}",
    );
    assert!(
        policy_text.contains(&seatbelt_protected_metadata_name_requirements(&slash_tmp)),
        "expected /tmp metadata protection regex requirements in policy:\n{policy_text}",
    );
    if let Some(tmpdir_env_var) = std::env::var("TMPDIR")
        .ok()
        .map(PathBuf::from)
        .and_then(|p| p.canonicalize().ok())
    {
        assert!(
            policy_text.contains(&seatbelt_protected_metadata_name_requirements(
                &tmpdir_env_var
            )),
            "expected TMPDIR metadata protection regex requirements in policy:\n{policy_text}",
        );
    }

    let expected_root = format!(
        "-DWRITABLE_ROOT_0={}",
        vulnerable_root_canonical.to_string_lossy()
    );
    assert!(
        args.contains(&expected_root),
        "missing {expected_root}: {args:#?}"
    );
    let expected_dot_git = format!(
        "-DWRITABLE_ROOT_0_EXCLUDED_0={}",
        dot_git_canonical.to_string_lossy()
    );
    assert!(
        args.contains(&expected_dot_git),
        "missing {expected_dot_git}: {args:#?}"
    );
    let expected_dot_codex = format!(
        "-DWRITABLE_ROOT_0_EXCLUDED_1={}",
        dot_codex_canonical.to_string_lossy()
    );
    assert!(
        args.contains(&expected_dot_codex),
        "missing {expected_dot_codex}: {args:#?}"
    );
    let expected_dot_agents = format!(
        "-DWRITABLE_ROOT_0_EXCLUDED_2={}",
        dot_agents_canonical.to_string_lossy()
    );
    assert!(
        args.contains(&expected_dot_agents),
        "missing {expected_dot_agents}: {args:#?}"
    );
    let expected_slash_tmp = format!("-DWRITABLE_ROOT_1={}", slash_tmp.to_string_lossy());
    assert!(
        args.contains(&expected_slash_tmp),
        "missing {expected_slash_tmp}: {args:#?}"
    );
    let command_index = args
        .iter()
        .position(|arg| arg == "--")
        .expect("seatbelt args should include command separator");
    assert_eq!(args[command_index + 1..], shell_command);
}

struct PopulatedTmp {
    /// Path containing protected metadata subfolders.
    /// For the purposes of this test, we consider this a "vulnerable" root
    /// because a bad actor could write to .git/hooks/pre-commit so an
    /// unsuspecting user would run code as privileged the next time they
    /// ran `git commit` themselves, or modified .codex/config.toml to
    /// contain `sandbox_mode = "danger-full-access"` so the agent would
    /// have full privileges the next time it ran in that repo.
    vulnerable_root: PathBuf,
    vulnerable_root_canonical: PathBuf,
    dot_git_canonical: PathBuf,
    dot_agents_canonical: PathBuf,
    dot_codex_canonical: PathBuf,

    /// Path without protected metadata subfolders.
    empty_root: PathBuf,
    /// Canonicalized version of `empty_root`.
    empty_root_canonical: PathBuf,
}

fn populate_tmpdir(tmp: &Path) -> PopulatedTmp {
    let vulnerable_root = tmp.join("vulnerable_root");
    fs::create_dir_all(&vulnerable_root).expect("create vulnerable_root");

    // TODO(mbolin): Should also support the case where `.git` is a file
    // with a gitdir: ... line.
    Command::new("git")
        .arg("init")
        .arg(".")
        .current_dir(&vulnerable_root)
        .output()
        .expect("git init .");

    fs::create_dir_all(vulnerable_root.join(".codex")).expect("create .codex");
    fs::write(
        vulnerable_root.join(".codex").join("config.toml"),
        "sandbox_mode = \"read-only\"\n",
    )
    .expect("write .codex/config.toml");

    let empty_root = tmp.join("empty_root");
    fs::create_dir_all(&empty_root).expect("create empty_root");

    // Ensure we have canonical paths for -D parameter matching.
    let vulnerable_root_canonical = vulnerable_root
        .canonicalize()
        .expect("canonicalize vulnerable_root");
    let dot_git_canonical = vulnerable_root_canonical.join(".git");
    let dot_agents_canonical = vulnerable_root_canonical.join(".agents");
    let dot_codex_canonical = vulnerable_root_canonical.join(".codex");
    let empty_root_canonical = empty_root.canonicalize().expect("canonicalize empty_root");
    PopulatedTmp {
        vulnerable_root,
        vulnerable_root_canonical,
        dot_git_canonical,
        dot_agents_canonical,
        dot_codex_canonical,
        empty_root,
        empty_root_canonical,
    }
}
