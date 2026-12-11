//! Exercise path-stable Linux credential projection through the helper executable.
use super::should_skip_bwrap_tests;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cargo_bin::cargo_bin;
use std::process::Command;

#[tokio::test]
async fn workspace_credentials_stay_masked_across_host_rotation() {
    let required_parent = std::env::var_os("CODEX_TEST_REQUIRED_CREDENTIAL_PROJECTION_PARENT");
    let required = required_parent.is_some();
    if should_skip_bwrap_tests().await {
        assert!(!required, "CI requires Linux sandbox namespaces");
        eprintln!("skipping credential projection: bubblewrap namespaces unavailable");
        return;
    }
    let home = match required_parent {
        Some(parent) => tempfile::tempdir_in(parent),
        None => tempfile::tempdir(),
    }
    .expect("fixture home");
    let project = home.path().join("project");
    std::fs::create_dir(&project).expect("create workspace");
    let profile = PermissionProfile::workspace_write_with(
        &[AbsolutePathBuf::from_absolute_path(&project).expect("absolute workspace")],
        NetworkSandboxPolicy::Enabled,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let mut policy = profile.file_system_sandbox_policy();
    policy.entries.push(FileSystemSandboxEntry::new(
        AbsolutePathBuf::from_absolute_path(home.path().join("denied"))
            .expect("absolute denied file")
            .into(),
        FileSystemAccessMode::Deny,
    ));
    // A nested read-only file makes the planner pin its writable parent with --bind-fd.
    let nested = project.join("nested");
    std::fs::create_dir(&nested).expect("create nested workspace directory");
    let protected = nested.join("protected");
    std::fs::write(&protected, "original").expect("create read-only file");
    policy.entries.push(FileSystemSandboxEntry::new(
        AbsolutePathBuf::from_absolute_path(protected)
            .expect("absolute protected file")
            .into(),
        FileSystemAccessMode::Read,
    ));
    let profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Enabled);
    let helper = cargo_bin("codex-linux-sandbox").expect("resolve sandbox binary");
    let mut probe = Command::new("python3");
    if option_env!("BAZEL_PACKAGE").is_some() {
        probe.env(
            "CARGO_BIN_EXE_bwrap",
            cargo_bin("bwrap").expect("resolve bwrap"),
        );
    }
    let result = probe
        .args(["-c", include_str!("credential_file_probe.py")])
        .arg(helper)
        .arg(home.path())
        .arg(serde_json::to_string(&profile).expect("serialize profile"))
        .output()
        .expect("run credential projection fixture");
    if !required && result.status.code() == Some(77) {
        eprint!("{}", String::from_utf8_lossy(&result.stderr));
        return;
    }
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    eprintln!("credential projection verified across host rotation");
}
