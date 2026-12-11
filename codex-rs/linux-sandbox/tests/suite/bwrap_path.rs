//! Writable PATH candidates must never run while constructing the sandbox.

#![cfg(target_os = "linux")]

use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cargo_bin::cargo_bin;
use codex_utils_cargo_bin::write_executable;
use pretty_assertions::assert_eq;
use std::process::Command;

#[test]
fn child_workdir_does_not_probe_or_launch_writable_parent_bwrap() {
    let temp = bwrap_tempdir();
    let workspace = temp.path().join("workspace");
    let cwd = workspace.join("service");
    let bin = workspace.join("bin");
    let marker = temp.path().join("outside-workspace");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    std::fs::create_dir_all(&bin).expect("create bin");
    let fake_bwrap = temp.path().join("bwrap");
    write_executable(
        &fake_bwrap,
        r#"#!/bin/bash
: > "$BWRAP_PROBE_MARKER"
if [[ $1 == --help ]]; then echo '--as-pid-1 --perms --argv0 --ro-bind-fd'; exit 0; fi
for arg in "$@"; do
    if [[ $arg == --launcher-statm-fd=* && /proc/self/fd/${arg#*=} -ef /proc/$PPID/statm ]]; then
        echo 'cleanup supervisor'
    fi
done
"#,
    )
    .expect("write fake bwrap");
    let policy = PermissionProfile::read_only()
        .file_system_sandbox_policy()
        .with_additional_writable_roots(
            &workspace,
            &[AbsolutePathBuf::try_from(workspace.clone()).expect("absolute workspace")],
        );
    let profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Restricted);
    let profile_json = serde_json::to_string(&profile).expect("serialize profile");
    let trusted_path = std::env::var_os("PATH").expect("PATH is set");
    let launch = |search_path: &std::ffi::OsStr, args: &[&str]| {
        Command::new(cargo_bin("codex-linux-sandbox").expect("resolve sandbox binary"))
            .arg("--sandbox-policy-cwd")
            .arg(&workspace)
            .arg("--command-cwd")
            .arg(&cwd)
            .arg("--permission-profile")
            .arg(&profile_json)
            .args(args)
            .current_dir(&cwd)
            .env("PATH", search_path)
            .env("BWRAP_PROBE_MARKER", &marker)
            .output()
            .expect("run sandbox")
    };
    // A trusted bwrap must receive the cleanup supervisor's handle, even without procfs.
    let control = launch(temp.path().as_os_str(), &["--no-proc", "--", "/bin/true"]);
    assert_eq!(control.stdout, b"cleanup supervisor\n", "{control:?}");
    std::fs::remove_file(&marker).expect("clear probe marker");
    std::fs::rename(&fake_bwrap, bin.join("bwrap")).expect("move bwrap into workspace");

    let run = |path: &std::ffi::OsStr, script: &str| launch(path, &["--", "/bin/sh", "-c", script]);
    let baseline = run(&trusted_path, "printf sandboxed");
    let stderr = String::from_utf8_lossy(&baseline.stderr);
    if !baseline.status.success()
        && [
            "bubblewrap is unavailable",
            "No permissions to create a new namespace",
            "setting up uid map: Permission denied",
            "bwrap: Failed to make / slave: Permission denied",
        ]
        .iter()
        .any(|message| stderr.contains(message))
    {
        eprintln!(
            "sandbox unavailable: {}",
            String::from_utf8_lossy(&baseline.stderr)
        );
        return;
    }
    assert_eq!(baseline.status.success(), true, "{baseline:?}");
    let denied_write = run(&trusted_path, ": > \"$BWRAP_PROBE_MARKER\"");
    assert_eq!(denied_write.status.success(), false, "{denied_write:?}");
    assert!(
        !marker.exists(),
        "sandbox must deny the outside-workspace write"
    );
    let hostile_path = std::env::join_paths(
        [bin]
            .into_iter()
            .chain(std::env::split_paths(&trusted_path)),
    )
    .expect("join PATH");
    let output = run(&hostile_path, "printf sandboxed");
    assert!(!marker.exists(), "writable bwrap ran before confinement");
    assert_eq!(output.status.success(), true, "{output:?}");
    assert_eq!(output.stdout, b"sandboxed");
}

fn bwrap_tempdir() -> tempfile::TempDir {
    // The positive control must be outside a checkout. Bazel runfiles already
    // meet that requirement and can be executable even when TMPDIR is noexec.
    if std::env::var_os("TEST_SRCDIR").is_some() {
        tempfile::tempdir_in(std::env::current_dir().expect("current directory"))
    } else {
        tempfile::tempdir()
    }
    .expect("create bwrap test directory")
}

#[test]
fn managed_network_does_not_probe_writable_bwrap() {
    let temp = bwrap_tempdir();
    let bin = temp.path().join("bin");
    let cwd = temp.path().join("cwd");
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    let bwrap = bin.join("bwrap");
    write_executable(&bwrap, "#!/bin/sh\n: > \"$BWRAP_PROBE_MARKER\"\nexit 1\n").unwrap();
    let run = |profile: &PermissionProfile, marker: &std::path::Path| {
        Command::new(cargo_bin("codex-linux-sandbox").expect("resolve sandbox binary"))
            .arg("--sandbox-policy-cwd")
            .arg(&cwd)
            .arg("--permission-profile")
            .arg(serde_json::to_string(profile).unwrap())
            .args([
                "--managed-network",
                r#"{"loopbackPorts":[9]}"#,
                "--",
                "/bin/true",
            ])
            .current_dir(&cwd)
            .env_clear()
            .env("PATH", &bin)
            .env("TMPDIR", temp.path())
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("BWRAP_PROBE_MARKER", marker)
            .output()
            .unwrap()
    };
    // Confirm this host reaches the capability probe without needing working
    // namespaces or bundled bubblewrap.
    let control_marker = temp.path().join("control");
    let control = run(&PermissionProfile::read_only(), &control_marker);
    assert!(
        control_marker.exists(),
        "probe was not reached: {control:?}"
    );

    let marker = temp.path().join("unrestricted");
    let output = run(&PermissionProfile::Disabled, &marker);
    assert!(
        !marker.exists(),
        "writable bwrap ran before network confinement: {output:?}"
    );

    std::fs::write(temp.path().join(".git"), "gitdir: bin\n").unwrap();
    let legacy = PermissionProfile::workspace_write_with(
        &[AbsolutePathBuf::try_from(temp.path()).unwrap()],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    )
    .materialize_project_roots_with_workspace_roots(&[
        AbsolutePathBuf::try_from(cwd.as_path()).unwrap()
    ]);
    let output = run(&legacy, &marker);
    assert!(
        !marker.exists(),
        "legacy gitfile carveout authorized its own bwrap: {output:?}"
    );
    let narrowed = run(&PermissionProfile::read_only(), &marker);
    assert!(!marker.exists(), "checkout bwrap ran: {narrowed:?}");
    std::fs::remove_file(temp.path().join(".git")).unwrap();

    let policy = PermissionProfile::read_only()
        .file_system_sandbox_policy()
        .with_additional_writable_roots(&cwd, &[AbsolutePathBuf::try_from(temp.path()).unwrap()]);
    let profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Restricted);
    // A removed project can still protect bin without making its executable trusted.
    let project = tempfile::tempdir_in(temp.path().parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&bin, project.path().join(".codex")).unwrap();
    let restrict =
        |p| PermissionProfile::from_runtime_permissions(&p, NetworkSandboxPolicy::Restricted);
    let parent = restrict(policy.with_additional_writable_roots(
        &cwd,
        &[AbsolutePathBuf::try_from(project.path()).unwrap()],
    ));
    let mut limited = PermissionProfile::read_only()
        .file_system_sandbox_policy()
        .with_additional_writable_roots(&cwd, &[AbsolutePathBuf::try_from(bin.as_path()).unwrap()]);
    let only_bin = restrict(limited.clone());
    limited.entries.retain(|entry| entry.access.can_write());
    for child in [&profile, &only_bin, &restrict(limited)] {
        use codex_protocol::intersect_effective_permission_profiles as intersect;
        let resumed = intersect(&parent, child, &cwd).unwrap();
        let repeated = intersect(child, &resumed, &cwd).unwrap();
        for effective in [&resumed, &repeated] {
            let policy = effective.file_system_sandbox_policy();
            assert!(!policy.can_write_local_path_with_cwd(&bin, &cwd));
            let output = run(effective, &marker);
            assert!(!marker.exists(), "untrusted probe: {output:?}");
        }
    }

    // A failed metadata walk must not make a writable PATH look read-only.
    let mut link = temp.path().join(".codex");
    for i in 0..48 {
        let next = temp.path().join(format!("hop-{i}"));
        std::os::unix::fs::symlink(&next, &link).unwrap();
        link = next;
    }
    std::fs::create_dir(&link).unwrap();
    let marker = temp.path().join("unresolved");
    let output = run(&profile, &marker);
    assert!(
        !marker.exists(),
        "unresolved writable bwrap was probed: {output:?}"
    );

    // With only cwd writable, its broken metadata must not hide the helper in sibling bin.
    std::os::unix::fs::symlink(temp.path().join(".codex"), cwd.join(".codex")).unwrap();
    let cwd_profile = PermissionProfile::workspace_write_with(
        &[],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let trusted_marker = temp.path().join("trusted");
    let output = run(&cwd_profile, &trusted_marker);
    assert!(trusted_marker.exists(), "trusted probe blocked: {output:?}");

    let ambient = PermissionProfile::workspace_write_with(
        &[],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ false,
        /*exclude_slash_tmp*/ true,
    );
    let output = run(&ambient, &marker);
    assert!(
        !marker.exists(),
        "unresolved temporary bwrap was probed: {output:?}"
    );

    // The repository can point .codex at its own bin directory before the sandbox starts.
    std::fs::remove_file(temp.path().join(".codex")).unwrap();
    std::os::unix::fs::symlink(&bin, temp.path().join(".codex")).unwrap();
    let output = run(&profile, &marker);
    assert!(
        !marker.exists(),
        "repository metadata authorized its own bwrap: {output:?}"
    );
    let output = run(&ambient, &marker);
    assert!(
        !marker.exists(),
        "temporary metadata authorized its own bwrap: {output:?}"
    );
}
