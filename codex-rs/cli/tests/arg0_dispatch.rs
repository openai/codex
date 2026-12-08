//! Exercises Linux sandbox helper dispatch through the real Codex CLI.
#![cfg(target_os = "linux")]

#[test]
fn fd_launch_dispatches_to_linux_sandbox() -> anyhow::Result<()> {
    assert_cmd::Command::new("/bin/sh")
        .args([
            "-ec",
            r#"exec 7<"$1"; exec /proc/self/fd/7 --apply-seccomp-then-exec --inner-exe-fd=7 --help"#,
            "sh",
        ])
        .arg(codex_utils_cargo_bin::cargo_bin("codex")?)
        .assert()
        .success()
        .stdout(predicates::str::contains("--sandbox-policy-cwd"));
    Ok(())
}
