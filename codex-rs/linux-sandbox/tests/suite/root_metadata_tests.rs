//! Approved root metadata writes must not remount targets hidden by executor-side denials.

use super::codex_linux_sandbox_exe;
use super::should_skip_bwrap_tests;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSandboxPolicyContext;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::fs;
use std::process::Command;

#[tokio::test]
async fn root_metadata_symlinks_cannot_reopen_approved_denials() {
    if should_skip_bwrap_tests().await {
        return;
    }
    let Some(bwrap) = codex_sandboxing::find_system_bwrap_in_path(
        &PermissionProfile::read_only().file_system_sandbox_policy(),
        &std::env::current_dir().expect("current directory"),
    ) else {
        eprintln!("skipping root metadata test: system bubblewrap is unavailable");
        return;
    };
    let fixture = tempfile::tempdir_in("/tmp").unwrap();
    let shm = fixture.path().join("shm");
    fs::create_dir_all(shm.join("group/repo/.git")).unwrap();
    fs::write(shm.join("group/repo/.git/config"), "original").unwrap();
    let work = fixture.path().join("work");
    let private = fixture.path().join("private");
    fs::create_dir_all(work.join("public")).unwrap();
    fs::create_dir_all(private.join("reopened")).unwrap();
    fs::write(work.join("public/secret"), "outside").unwrap();
    fs::write(private.join("reopened/secret"), "private").unwrap();
    fs::write(private.join("sibling"), "sibling").unwrap();
    let sandbox_exe = codex_linux_sandbox_exe();
    codex_utils_cargo_bin::copy_executable(&sandbox_exe, &work.join("sandbox")).unwrap();
    // Carry the bundled fallback into the isolated root. Cargo builds without
    // an embedded digest can use the system binary when no bundle is available.
    let fixture_bwrap = codex_linux_sandbox::find_bundled_bwrap_for_exe(
        &sandbox_exe,
        &std::env::current_dir().expect("current directory"),
        |key| std::env::var_os(key),
    )
    .map(AbsolutePathBuf::into_path_buf)
    .or_else(|| {
        option_env!("CODEX_BWRAP_SHA256")
            .is_none_or(|digest| digest.chars().all(|character| character == '0'))
            .then(|| bwrap.clone())
    })
    .expect("digest-verified builds require the matching bundled bubblewrap");
    let resources = work.join("codex-resources");
    fs::create_dir(&resources).unwrap();
    codex_utils_cargo_bin::copy_executable(&fixture_bwrap, &resources.join("bwrap")).unwrap();

    let path_entry = |path: &str, access| {
        FileSystemSandboxEntry::new(
            AbsolutePathBuf::from_absolute_path(path).unwrap().into(),
            access,
        )
    };
    let cwd = AbsolutePathBuf::from_absolute_path("/tmp").unwrap().into();
    let context = FileSystemSandboxPolicyContext {
        cwd: &cwd,
        workspace_roots: std::slice::from_ref(&cwd),
        user_home_dir: None,
        temporary_directories: Some(&[]),
    };
    let approved = |denied: &str| {
        let mut policy = FileSystemSandboxPolicy::read_only();
        policy
            .entries
            .push(path_entry(denied, FileSystemAccessMode::Deny));
        policy.for_approved_command(&context)
    };
    let run_with_mounts = |policy: &FileSystemSandboxPolicy,
                           private_mount: &str,
                           codex_target: &str,
                           script: &str,
                           mounts: &[&str]| {
        let profile =
            PermissionProfile::from_runtime_permissions(policy, NetworkSandboxPolicy::Enabled);
        let mut command = Command::new(&bwrap);
        // A nested user namespace may not map parent UID 0 without CAP_SETFCAP.
        // Keep the caller distinct from unmapped owners (usually 65534).
        command.args(["--unshare-user", "--uid", "1000", "--gid", "1000"]);
        command.args(["--die-with-parent", "--tmpfs", "/"]);
        command.args(
            "--ro-bind /usr /usr --ro-bind /etc /etc --proc /proc --dev /dev".split_whitespace(),
        );
        command.args("--dir /run --dir /.agents --symlink /private-link /.git".split_whitespace());
        command.args(["--symlink", codex_target, "/.codex"]);
        command.args(["--symlink", "/private/reopened", "/private-link"]);
        for path in ["/bin", "/sbin", "/lib", "/lib64"] {
            if let Ok(metadata) = fs::symlink_metadata(path) {
                if metadata.file_type().is_symlink() {
                    command
                        .arg("--symlink")
                        .arg(fs::read_link(path).unwrap())
                        .arg(path);
                } else {
                    command.args(["--ro-bind", path, path]);
                }
            }
        }
        command.arg("--bind").arg(&work).arg("/tmp");
        command.arg("--bind").arg(&shm).arg("/dev/shm");
        command.args(mounts);
        command.arg("--bind").arg(&private).arg(private_mount);
        if private_mount != "/private" {
            command.args(["--symlink", private_mount, "/private"]);
        }
        command.args(
            "--chdir /tmp --setenv TMPDIR /tmp --setenv PATH /usr/bin:/bin".split_whitespace(),
        );
        command.args(
            "-- /tmp/sandbox --sandbox-policy-cwd /tmp --permission-profile".split_whitespace(),
        );
        command.arg(serde_json::to_string(&profile).unwrap());
        command.args(["--", "/bin/sh", "-c", script]);
        command.output().unwrap()
    };

    let run = |policy: &FileSystemSandboxPolicy,
               private_mount: &str,
               codex_target: &str,
               script: &str| {
        run_with_mounts(policy, private_mount, codex_target, script, &[])
    };
    let private_denied = approved("/private");
    let script = r#"
        set -eu
        if cat /private/reopened/secret >/dev/null 2>&1 ||
           cat /.codex/secret >/dev/null 2>&1 || cat /.git/secret >/dev/null 2>&1; then exit 21; fi
        if (printf bad > /.codex/changed) 2>/dev/null; then exit 22; fi
        printf good > /.agents/allowed
        printf good > /tmp/marker
        printf 'root-metadata-denials-held\n'
    "#;
    let output = run(&private_denied, "/private", "/private/reopened", script);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.starts_with("bwrap: Creating new namespace failed")
        || stderr.contains("No permissions to create a new namespace")
        || stderr.contains("setting up uid map")
    {
        eprintln!("skipping root metadata test: {stderr}");
        return;
    }
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"root-metadata-denials-held\n");
    assert_eq!(fs::read_to_string(work.join("marker")).unwrap(), "good");
    assert!(!private.join("reopened/changed").exists());

    let script = r#"
        set -eu
        printf safe > /.codex/allowed
        if cat /.git/secret >/dev/null 2>&1; then exit 23; fi
    "#;
    let output = run(&private_denied, "/private", "/tmp/public", script);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        fs::read_to_string(work.join("public/allowed")).unwrap(),
        "safe"
    );

    let script = r#"
        set -eu
        rm /private
        ln -s /tmp/public /private
        cat /.codex/secret
    "#;
    let output = run(&private_denied, "/real-private", "/private", script);
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(
        "cannot enforce sandbox deny-read path /private because it crosses writable symlink /private"
    ), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");

    // A writable / restores host shared memory under the synthetic /dev.
    // Moving an ancestor there would lose the nested root on the next launch.
    let mut nested = private_denied.clone();
    nested.entries.push(path_entry(
        "/dev/shm/group/repo",
        FileSystemAccessMode::Write,
    ));
    for script in [
        r#"set -eu
           cd /dev/shm
           mkdir group/sibling
           mv group/sibling group/allowed
           mv group moved 2>/dev/null || :"#,
        r#"set -eu
           cd /dev/shm
           if test -d moved; then cd moved; else cd group; fi
           printf good > allowed/marker
           if (printf bad > repo/.git/config) 2>/dev/null; then exit 25; fi"#,
    ] {
        let output = run(&nested, "/private", "/private/reopened", script);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
    assert_eq!(fs::read(shm.join("group/allowed/marker")).unwrap(), b"good");
    assert_eq!(
        fs::read(shm.join("group/repo/.git/config")).unwrap(),
        b"original"
    );

    let mut reopened = private_denied;
    reopened
        .entries
        .push(path_entry("/private/reopened", FileSystemAccessMode::Write));
    let script = r#"
        set -eu
        test "$(cat /.codex/secret)" = private
        if cat /private/sibling >/dev/null 2>&1; then exit 24; fi
    "#;
    let output = run(&reopened, "/private", "/private/reopened", script);
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let output = run(
        &approved("/.codex/secret"),
        "/private",
        "/private/reopened",
        "true",
    );
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(
        "cannot enforce sandbox deny-read path /.codex/secret because it crosses writable symlink /.codex"
    ), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");

    // The host /etc denies writes by mode. A read-only bind of the host's
    // shared memory denies them by mount flags. Neither proves a second
    // mount has the same permissions or maps the directory owner the same way.
    let name = fixture.path().file_name().unwrap().to_str().unwrap();
    for (source, parent) in [("/etc", "/etc"), ("/dev/shm", "/locked")] {
        if !rustix::fs::stat(source)
            .is_ok_and(|stat| stat.st_uid != rustix::process::geteuid().as_raw())
        {
            continue;
        }
        let mut policy = approved(&format!("{parent}/{name}"));
        let mut mounts = Vec::new();
        if parent != source {
            // Exercise a pinned read-only carveout as well as approved writes to /etc.
            policy
                .entries
                .push(path_entry(parent, FileSystemAccessMode::Read));
            mounts.extend(["--ro-bind", source, parent]);
        }
        let run = |mounts: &[&str]| {
            run_with_mounts(&policy, "/private", "/tmp/public", "echo started", mounts)
        };
        let output = run(&mounts);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, b"started\n");
        mounts.extend(["--bind", source, "/alias"]);
        let output = run(&mounts);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("error building bubblewrap command"),
            "{output:?}"
        );
        assert!(output.stdout.is_empty(), "{output:?}");
    }
}

#[test_case::test_case("workspace", "shared", false; "sibling_roots")]
#[test_case::test_case("shared/workspace", "shared", false; "workspace_under_tmpdir")]
#[test_case::test_case("workspace", "workspace/shared", false; "tmpdir_under_workspace")]
#[test_case::test_case("workspace", "shared", true; "shared_gitfile")]
#[test_case::test_case("shared/workspace", "shared", true; "shared_gitfile_nested_workspace")]
#[tokio::test]
async fn shared_tmpdir_metadata_cannot_restrict_the_workspace(
    workspace_path: &str,
    scratch_path: &str,
    gitfile: bool,
) {
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSpecialPath;

    if should_skip_bwrap_tests().await {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let workspace = AbsolutePathBuf::try_from(fixture.path().join(workspace_path)).unwrap();
    let scratch = AbsolutePathBuf::try_from(fixture.path().join(scratch_path)).unwrap();
    let target = workspace.join("target");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    if gitfile {
        let gitdir = format!("gitdir: {}\n", target.display());
        fs::write(scratch.join(".git"), gitdir).unwrap();
    } else {
        std::os::unix::fs::symlink(&workspace, scratch.join(".git")).unwrap();
    }

    let write = |path| FileSystemSandboxEntry::new(path, FileSystemAccessMode::Write);
    let ambient = write(FileSystemPath::Special {
        value: FileSystemSpecialPath::Tmpdir,
    });
    let explicit = write(scratch.clone().into());
    let alias: codex_protocol::permissions::RawFileSystemPath =
        serde_json::from_value(serde_json::json!({
            "type": "path", "path": format!("{}/", scratch.as_path().display()),
        }))
        .unwrap();
    let alias = write(FileSystemPath::try_from(alias).unwrap());
    let tmpdir = Some(scratch.as_path().to_str().unwrap());
    // Without a TMPDIR grant the layouts are equivalent. Check unset and empty once.
    let check_unbound = !gitfile && workspace_path == "workspace" && scratch_path == "shared";
    let mut cases = vec![
        ("ambient", vec![&ambient], tmpdir, true),
        ("explicit", vec![&explicit], tmpdir, false),
        ("explicit-first", vec![&explicit, &ambient], tmpdir, false),
        ("ambient-first", vec![&ambient, &explicit], tmpdir, false),
        ("literal-alias", vec![&ambient, &alias], tmpdir, false),
        ("missing", vec![&ambient], None, true),
        ("empty", vec![&ambient], Some(""), true),
    ];
    let link = workspace.join("tmp");
    if workspace.starts_with(&scratch) {
        std::os::unix::fs::symlink(&scratch, &link).unwrap();
        cases.push(("via-link", vec![&ambient], link.as_path().to_str(), true));
        if gitfile {
            cases.push(("literal-tilde", vec![&ambient], tmpdir, true));
        }
    }
    for (name, temp_rules, env_value, writable) in cases {
        if gitfile && name == "via-link" {
            fs::create_dir(scratch.join("admin")).unwrap();
            fs::write(scratch.join(".git"), "gitdir: admin\n").unwrap();
        }
        if env_value.is_none_or(str::is_empty) && !check_unbound {
            continue;
        }
        let mut policy = FileSystemSandboxPolicy::read_only();
        policy.entries.push(write(workspace.clone().into()));
        policy.entries.extend(temp_rules.into_iter().cloned());
        let profile =
            PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Enabled);
        let mut env = super::create_env_from_core_vars();
        env.remove("TMPDIR");
        if name == "literal-tilde" {
            let admin = scratch.as_path().join("~/admin");
            fs::create_dir_all(&admin).unwrap();
            fs::write(
                scratch.join(".git"),
                format!("gitdir: {}\n", admin.display()),
            )
            .unwrap();
            env.insert("HOME".to_owned(), workspace.display().to_string());
        }
        if let Some(value) = env_value {
            env.insert("TMPDIR".to_owned(), value.to_owned());
        }
        let script = r#"
            set -eu
            printf allowed > "$1"
            if [ -n "${TMPDIR:-}" ]; then
                if rm -f "$TMPDIR/.git" 2>/dev/null; then exit 21; fi
                if test -f "$TMPDIR/.git"; then printf allowed > "$TMPDIR/sibling"; fi
                admin="$TMPDIR/admin"
                if [ "$1" = literal-tilde ]; then admin="$TMPDIR/~/admin"; fi
                if test -d "$admin" && (printf bad > "$admin/config") 2>/dev/null; then exit 22; fi
            fi
            (printf allowed > "target/$1") 2>/dev/null || :
        "#;
        let output = super::run_cmd_result_with_permission_profile_for_cwd(
            &["/bin/sh", "-c", script, "sh", name],
            workspace.clone(),
            profile,
            env,
            super::LONG_TIMEOUT_MS,
            /*use_legacy_landlock*/ false,
        )
        .await;
        if !gitfile && !writable {
            // Bubblewrap cannot pin a protected symlink while its parent remains writable.
            let output = super::expect_denied(output, name);
            let link = scratch.join(".git");
            let link = link.display();
            assert!(output.stderr.text.contains(&format!(
                "cannot enforce sandbox read-only path {link} because it crosses writable symlink {link}"
            )), "{name}: {}", output.stderr.text);
            assert!(!workspace.join(name).exists());
            continue;
        }
        let output = output.unwrap();
        assert_eq!(output.exit_code, 0, "{name}: {}", output.stderr.text);
        assert!(workspace.join(name).exists(), "{name}");
        assert_eq!(target.join(name).exists(), writable, "{name}");
    }
}
