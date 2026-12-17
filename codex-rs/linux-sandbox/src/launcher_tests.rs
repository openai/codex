//! Verify system bubblewrap selection and legacy fd mount translation.

use super::*;
use pretty_assertions::assert_eq;
use tempfile::NamedTempFile;

#[test]
fn prefers_system_bwrap_when_help_lists_argv0() {
    let fake_bwrap = NamedTempFile::new().expect("temp file");
    let fake_bwrap_path = fake_bwrap.path();
    let expected = AbsolutePathBuf::from_absolute_path(fake_bwrap_path).expect("absolute");

    assert_eq!(
        system_bwrap_launcher_for_path_with_probe(fake_bwrap_path, |_| {
            Some(SystemBwrapCapabilities {
                supports_argv0: true,
                supports_perms: true,
                supports_fd_binds: true,
            })
        }),
        Some(SystemBwrapLauncher {
            program: expected,
            supports_argv0: true,
            supports_fd_binds: true,
        })
    );
}

#[test]
fn prefers_system_bwrap_when_system_bwrap_lacks_argv0() {
    let fake_bwrap = NamedTempFile::new().expect("temp file");
    let fake_bwrap_path = fake_bwrap.path();

    assert_eq!(
        system_bwrap_launcher_for_path_with_probe(fake_bwrap_path, |_| {
            Some(SystemBwrapCapabilities {
                supports_argv0: false,
                supports_perms: true,
                supports_fd_binds: false,
            })
        }),
        Some(SystemBwrapLauncher {
            program: AbsolutePathBuf::from_absolute_path(fake_bwrap_path).expect("absolute"),
            supports_argv0: false,
            supports_fd_binds: false,
        })
    );
}

#[test]
fn ignores_system_bwrap_when_system_bwrap_lacks_perms() {
    let fake_bwrap = NamedTempFile::new().expect("temp file");

    assert_eq!(
        system_bwrap_launcher_for_path_with_probe(fake_bwrap.path(), |_| {
            Some(SystemBwrapCapabilities {
                supports_argv0: false,
                supports_perms: false,
                supports_fd_binds: false,
            })
        }),
        None
    );
}

#[test]
fn detects_fd_backed_mount_support_in_system_bwrap_help() {
    let temp_dir = tempfile::tempdir().expect("temp directory");
    let fake_bwrap_path = temp_dir.path().join("bwrap");
    codex_utils_cargo_bin::write_executable(
        &fake_bwrap_path,
        "#!/bin/sh\nprintf '%s\\n' '--as-pid-1' '--perms' '--argv0' '--bind-fd' '--ro-bind-fd'\n",
    )
    .expect("write fake bubblewrap");

    assert_eq!(
        system_bwrap_capabilities(&fake_bwrap_path),
        Some(SystemBwrapCapabilities {
            supports_argv0: true,
            supports_perms: true,
            supports_fd_binds: true,
        })
    );
}

#[test]
fn translates_multiple_fd_mounts_for_legacy_system_bubblewrap() {
    use crate::mounts::Op;
    use crate::mounts::Source;
    use std::os::fd::AsRawFd;
    let source = || Source::Fd(File::open("/").unwrap());
    let args = vec![
        "bwrap".to_string(),
        "--die-with-parent".to_string(),
        "--".to_string(),
        "codex-linux-sandbox".to_string(),
        "--apply-seccomp-then-exec".to_string(),
        "--".to_string(),
        "echo".to_string(),
        "--ro-bind-fd".to_string(),
    ];
    let plan = crate::bwrap::BwrapArgs {
        args,
        mounts: vec![
            Op::Write(source()).at("/tmp/first"),
            Op::Read(source()).at("/tmp/second:with-colon"),
        ],
        preserved_files: Vec::new(),
        synthetic_mount_targets: Vec::new(),
        registry: None,
        proc_self_fd_access: crate::bwrap::ProcAccess::Fresh,
    }
    .render(/*native_fd_binds*/ false)
    .unwrap();
    let first = plan.preserved_files[0].as_raw_fd();
    let second = plan.preserved_files[1].as_raw_fd();
    assert_eq!(
        plan.args,
        vec![
            "bwrap".to_string(),
            "--die-with-parent".to_string(),
            "--bind".to_string(),
            format!("/proc/self/fd/{first}"),
            "/tmp/first".to_string(),
            "--ro-bind".to_string(),
            format!("/proc/self/fd/{second}"),
            "/tmp/second:with-colon".to_string(),
            "--".to_string(),
            "codex-linux-sandbox".to_string(),
            "--verify-fd-mount".to_string(),
            format!("{first}:/tmp/first"),
            "--verify-fd-mount".to_string(),
            format!("{second}:/tmp/second:with-colon"),
            "--apply-seccomp-then-exec".to_string(),
            "--".to_string(),
            "echo".to_string(),
            "--ro-bind-fd".to_string(),
        ]
    );
}

#[test]
fn rejects_fd_mounts_without_the_trusted_inner_sandbox_stage() {
    let mut argv = vec![
        "bwrap".to_string(),
        "--".to_string(),
        "/bin/true".to_string(),
        "--".to_string(),
        "--apply-seccomp-then-exec".to_string(),
    ];

    let verify = vec!["--verify-fd-mount".into(), "7:/tmp".into()];
    assert!(insert_mount_verification(&mut argv, verify).is_err());
}

#[test]
fn ignores_system_bwrap_when_system_bwrap_is_missing() {
    assert_eq!(
        system_bwrap_launcher_for_path(Path::new("/definitely/not/a/bwrap")),
        None
    );
}
