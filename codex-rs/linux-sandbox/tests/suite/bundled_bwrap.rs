#![cfg(target_os = "linux")]

use codex_linux_sandbox::BUNDLED_BWRAP_DIGEST_VERIFICATION_FAILURE_EXIT_CODE;
use codex_protocol::models::PermissionProfile;
use codex_utils_cargo_bin::copy_executable;
use pretty_assertions::assert_eq;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

#[test]
fn packaged_bwrap_rejects_tampering() {
    if option_env!("BAZEL_PACKAGE").is_none()
        && option_env!("CODEX_BWRAP_SHA256")
            .is_none_or(|digest| digest.trim_matches('0').is_empty())
    {
        return;
    }
    let bwrap_binary = codex_utils_cargo_bin::cargo_bin("bwrap").expect("built bwrap");

    let original_bwrap_bytes =
        std::fs::read(&bwrap_binary).expect("built bwrap should be readable");

    let package = tempfile::tempdir().expect("package directory should be created");
    let resources = package.path().join("codex-resources");
    std::fs::create_dir(&resources).expect("package resource directory should be created");

    let sandbox_binary = package.path().join("codex-linux-sandbox");
    copy_executable(
        Path::new(env!("CARGO_BIN_EXE_codex-linux-sandbox")),
        &sandbox_binary,
    )
    .expect("sandbox binary should be copied into the package");

    let bundled_bwrap = resources.join("bwrap");
    copy_executable(&bwrap_binary, &bundled_bwrap)
        .expect("built bwrap should be copied into the package");
    let mut seal_original = codex_linux_sandbox::prepare_bundled_bwrap(&sandbox_binary);

    let permission_profile = serde_json::to_string(&PermissionProfile::read_only())
        .expect("read-only permission profile should serialize");
    let run_sandbox = |helper_args: &[&str]| {
        Command::new(&sandbox_binary)
            .args(helper_args)
            .arg("--sandbox-policy-cwd")
            .arg(package.path())
            .arg("--permission-profile")
            .arg(&permission_profile)
            .arg("--no-proc")
            .arg("--")
            .arg("/bin/true")
            .env_clear()
            .env("PATH", package.path())
            .output()
            .expect("sandbox binary should start")
    };

    let original_output = run_sandbox(&[]);
    assert_ne!(
        original_output.status.code(),
        Some(BUNDLED_BWRAP_DIGEST_VERIFICATION_FAILURE_EXIT_CODE),
        "sandbox should accept the digest of the unmodified bundled bwrap"
    );

    std::fs::remove_file(&bundled_bwrap).expect("read-only bundled bwrap should be replaceable");
    let mut tampered_bwrap_bytes = original_bwrap_bytes.clone();
    tampered_bwrap_bytes.push(0);
    // Write data to a separate inode, then publish it through the descriptor-safe helper.
    let tampered_data = package.path().join("tampered-bwrap-data");
    std::fs::write(&tampered_data, &tampered_bwrap_bytes)
        .expect("modified bwrap data should be written");
    copy_executable(&tampered_data, &bundled_bwrap)
        .expect("modified bwrap should be copied into the package");
    let bwrap_permissions = std::fs::metadata(&bwrap_binary)
        .expect("built bwrap metadata should be readable")
        .permissions();
    std::fs::set_permissions(&bundled_bwrap, bwrap_permissions)
        .expect("bundled bwrap should remain executable");

    let sealed = match seal_original() {
        Ok(Some(file)) => Some(file),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => None,
        result => panic!("expected to seal the original bwrap after replacement: {result:?}"),
    };
    if let Some(file) = sealed {
        let flags = rustix::io::fcntl_getfd(&file).expect("read captured fd flags");
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        let snapshot = format!("/proc/self/fd/{}", file.as_raw_fd());
        assert_eq!(
            std::fs::read(&snapshot).expect("read snapshot"),
            original_bwrap_bytes
        );
        assert!(std::fs::write(snapshot, b"tamper").is_err());
        let mut seal_replacement = codex_linux_sandbox::prepare_bundled_bwrap(&sandbox_binary);
        let err = seal_replacement().expect_err("sealing must reject the replacement");
        assert!(
            err.to_string()
                .contains("bundled bubblewrap digest mismatch")
        );
    }
    let tampered_output = run_sandbox(&[]);
    assert_eq!(
        tampered_output.status.code(),
        Some(BUNDLED_BWRAP_DIGEST_VERIFICATION_FAILURE_EXIT_CODE),
        "sandbox should reject the tampered bundled bwrap"
    );

    let pin_helper = "--pin-inner-helper-with-fallback=/unused";
    let strict = run_sandbox(&[pin_helper]);
    assert!(String::from_utf8_lossy(&strict.stderr).contains("no verified sealed copy"));
    let rejected = run_sandbox(&[pin_helper, "--bundled-bwrap-rejected"]);
    assert_eq!(
        rejected.status.code(),
        Some(BUNDLED_BWRAP_DIGEST_VERIFICATION_FAILURE_EXIT_CODE)
    );
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("digest mismatch"));
    let fallback = run_sandbox(&[pin_helper, "--allow-unsealed-bwrap"]);
    assert_eq!(fallback.status.code(), tampered_output.status.code());
}
