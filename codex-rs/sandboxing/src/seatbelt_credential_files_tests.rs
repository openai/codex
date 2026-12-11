#![cfg(test)]

use super::protect_credential_files;
use crate::seatbelt::CreateSeatbeltCommandArgsParams;
use crate::seatbelt::MACOS_PATH_TO_SEATBELT_EXECUTABLE;
use crate::seatbelt::create_seatbelt_command_args;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::SandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::Command;
use codex_utils_pty::DescriptorPolicy;
use codex_utils_pty::SpawnFallback;
use pretty_assertions::assert_eq;
use std::ffi::CString;
use std::fs;
use std::io::Seek;
use std::io::SeekFrom;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;

// Launched in a separate test process so the exact same syscall runs with and
// without the generated Seatbelt profile. No copy fallback can hide a denial.
#[test]
fn credential_file_clonefile_probe() {
    let Some(source) = std::env::var_os("CODEX_TEST_CLONE_SOURCE") else {
        return;
    };
    let destination = std::env::var_os("CODEX_TEST_CLONE_DESTINATION").expect("clone destination");
    let expected = std::env::var("CODEX_TEST_CLONE_EXPECTED").expect("clone outcome");
    let source = CString::new(source.as_os_str().as_bytes()).expect("source path");
    let destination = CString::new(destination.as_os_str().as_bytes()).expect("destination path");
    // SAFETY: both paths are live NUL-terminated strings and flags are zero.
    let result = unsafe {
        libc::clonefile(source.as_ptr(), destination.as_ptr(), /*flags*/ 0)
    };
    match expected.as_str() {
        "allowed" => assert_eq!(result, 0, "clonefile: {}", std::io::Error::last_os_error()),
        "denied" => {
            assert_eq!(result, -1, "clonefile unexpectedly succeeded");
            assert!(matches!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EACCES | libc::EPERM)
            ));
        }
        _ => panic!("unknown clone outcome"),
    }
}

#[tokio::test]
async fn credential_file_policy_denies_clonefile_of_readable_siblings() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let protected = dir.path().join("protected");
    let sibling = dir.path().join("sibling");
    let control_clone = dir.path().join("control-clone");
    let sandbox_clone = dir.path().join("sandbox-clone");
    fs::write(&protected, "synthetic-secret\n").expect("write protected fixture");
    fs::write(&sibling, "synthetic-sibling\n").expect("write sibling");

    let executable = std::env::current_exe().expect("test executable");
    let test_name = format!(
        "{}::credential_file_clonefile_probe",
        module_path!().split_once("::").expect("crate module").1
    );
    let control = std::process::Command::new(&executable)
        .args(["--exact", &test_name, "--nocapture"])
        .env("CODEX_TEST_CLONE_SOURCE", &sibling)
        .env("CODEX_TEST_CLONE_DESTINATION", &control_clone)
        .env("CODEX_TEST_CLONE_EXPECTED", "allowed")
        .output()
        .expect("run clone control");
    assert!(
        control.status.success(),
        "clone control failed: {control:?}"
    );
    assert!(String::from_utf8_lossy(&control.stdout).contains("1 passed"));
    assert_eq!(
        fs::read(&control_clone).expect("read control clone"),
        b"synthetic-sibling\n"
    );

    let script = r#"
set -eu
test "$(/bin/cat "$1")" = synthetic-sibling
exec "$2" --exact "$3" --nocapture
"#;
    let args = vec![
        "bash".to_string(),
        sibling.to_string_lossy().into_owned(),
        executable.to_string_lossy().into_owned(),
        test_name,
    ];
    let mut argv = command_for(dir.path(), script, &args);
    protect_credential_files(&mut argv, std::slice::from_ref(&protected))
        .expect("protect credential path");
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(dir.path())
        .env("CODEX_TEST_CLONE_SOURCE", &sibling)
        .env("CODEX_TEST_CLONE_DESTINATION", &sandbox_clone)
        .env("CODEX_TEST_CLONE_EXPECTED", "denied")
        .descriptor_policy(DescriptorPolicy::Explicit)
        .fallback(SpawnFallback::ReturnError);
    let output = command
        .spawn()
        .expect("spawn protected clone probe")
        .wait_with_output()
        .await
        .expect("wait for protected clone probe");
    assert!(
        output.status.success(),
        "protected clone probe failed: {output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    assert!(
        !sandbox_clone.exists(),
        "denied clone must not leave a file"
    );
}

fn command_for(workspace: &Path, script: &str, args: &[String]) -> Vec<String> {
    let mut policy = FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd(
        &SandboxPolicy::new_workspace_write_policy(),
        workspace,
    );
    policy.entries.push(FileSystemSandboxEntry::new(
        AbsolutePathBuf::from_absolute_path(workspace.join("policy-denied"))
            .expect("absolute policy path")
            .into(),
        FileSystemAccessMode::Deny,
    ));
    let mut script_args = vec![
        "/bin/bash".to_string(),
        "-c".to_string(),
        script.to_string(),
    ];
    script_args.extend(args.iter().cloned());
    let args = create_seatbelt_command_args(CreateSeatbeltCommandArgsParams {
        command: script_args,
        file_system_sandbox_policy: &policy,
        network_sandbox_policy: NetworkSandboxPolicy::Restricted,
        sandbox_policy_cwd: workspace,
        enforce_managed_network: false,
        managed_network: None,
        extra_allow_unix_sockets: &[],
    })
    .expect("generate Seatbelt arguments");
    let mut command = vec![MACOS_PATH_TO_SEATBELT_EXECUTABLE.to_string()];
    command.extend(args);
    command
}

#[test]
fn rejects_existing_hardlinks_and_keeps_command_on_error() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let protected = dir.path().join("secret");
    fs::write(&protected, "synthetic").expect("write fixture");
    fs::hard_link(&protected, dir.path().join("other-name")).expect("create hardlink");
    let mut command = command_for(dir.path(), "exit 0", &[]);
    let original = command.clone();
    assert!(protect_credential_files(&mut command, &[protected]).is_err());
    assert_eq!(command, original);
}

#[test]
fn rejects_symlink_ancestors_without_changing_the_command() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let target = dir.path().join("target");
    fs::create_dir(&target).expect("create target directory");
    fs::write(target.join("secret"), "synthetic").expect("write fixture");
    let alias = dir.path().join("alias");
    symlink(&target, &alias).expect("create ancestor symlink");
    let mut command = command_for(dir.path(), "exit 0", &[]);
    let original = command.clone();
    assert!(protect_credential_files(&mut command, &[alias.join("secret")]).is_err());
    assert_eq!(command, original);
}

#[tokio::test]
async fn credential_file_ancestor_retarget_does_not_block_unrelated_reads() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let tree = dir.path().join("tree");
    let parent = tree.join("parent");
    let target = tree.join("target");
    fs::create_dir_all(&parent).expect("create parent directory");
    fs::create_dir(&target).expect("create target directory");
    let protected = parent.join("secret");
    let readable = target.join("secret");
    let sibling = dir.path().join("sibling");
    fs::write(&protected, "synthetic-original\n").expect("write protected fixture");
    fs::write(&readable, "synthetic-control\n").expect("write independent fixture");
    fs::write(&sibling, "sibling\n").expect("write sibling");
    let script = r#"
set -eu
protected=$1 readable=$2 sibling=$3
test "$(/bin/cat "$readable")" = synthetic-control
test "$(/bin/cat "$sibling")" = sibling
if /bin/cat "$protected" >/dev/null 2>&1; then exit 21; fi
printf 'ready\n'
IFS= read -r go
test "$go" = go
if /bin/cat "$protected" >/dev/null 2>&1; then exit 22; fi
test "$(/bin/cat "$readable")" = synthetic-control
printf 'updated\n' > "$sibling"
printf 'passed\n'
"#;
    let args = vec![
        "bash".to_string(),
        protected.to_string_lossy().into_owned(),
        readable.to_string_lossy().into_owned(),
        sibling.to_string_lossy().into_owned(),
    ];
    let mut argv = command_for(dir.path(), script, &args);
    protect_credential_files(&mut argv, std::slice::from_ref(&protected))
        .expect("protect credential path");
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(dir.path())
        .descriptor_policy(DescriptorPolicy::Explicit)
        .fallback(SpawnFallback::ReturnError);
    let mut child = command.spawn().expect("spawn protected command");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe"));
    let mut ready = String::new();
    stdout.read_line(&mut ready).await.expect("read readiness");
    assert_eq!(ready, "ready\n");
    fs::rename(&parent, tree.join("previous-parent")).expect("host moves parent");
    symlink(&target, &parent).expect("host retargets parent");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(b"go\n")
        .await
        .expect("release child");
    let mut result = String::new();
    stdout.read_line(&mut result).await.expect("read result");
    let status = child.wait().await.expect("wait for child");
    assert!(status.success(), "protected command failed: {status}");
    assert_eq!(result, "passed\n");
    assert_eq!(
        fs::read_to_string(sibling).expect("read sibling"),
        "updated\n"
    );
}

#[tokio::test]
async fn credential_file_denials_preserve_siblings_and_close_inherited_fds() {
    let dir = tempfile::tempdir_in("/tmp").expect("fixture under the macOS system alias");
    let protected = dir.path().join("secret 'quoted\" file");
    let alias = dir.path().join("alias");
    let sibling = dir.path().join("sibling");
    let independently_denied = dir.path().join("policy-denied");
    fs::write(&protected, "synthetic-original\n").expect("write fixture");
    fs::write(&sibling, "sibling\n").expect("write sibling");
    fs::write(&independently_denied, "independent-deny\n").expect("write independent fixture");
    symlink(&protected, &alias).expect("create symlink");

    let mut file = fs::File::open(&protected).expect("open fixture");
    // SAFETY: fcntl creates a separately owned inheritable descriptor.
    let raw_fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 200) };
    assert!(raw_fd >= 200);
    // SAFETY: the descriptor was just returned by fcntl and has no other owner.
    let _inherited = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut fd_control = Command::new("/bin/bash");
    fd_control
        .args([
            "-c",
            "eval \"IFS= read -r value <&$OPEN_FD\"; printf '%s' \"$value\"",
        ])
        .env("OPEN_FD", raw_fd.to_string())
        .descriptor_policy(DescriptorPolicy::Inherit)
        .fallback(SpawnFallback::ReturnError);
    let output = fd_control
        .spawn()
        .expect("spawn descriptor control")
        .wait_with_output()
        .await
        .expect("wait for descriptor control");
    assert!(
        output.status.success(),
        "inherited descriptor control failed"
    );
    assert_eq!(output.stdout, b"synthetic-original");

    let control_argv = command_for(
        dir.path(),
        "/bin/cat \"$1\"",
        &["bash".to_string(), protected.to_string_lossy().into_owned()],
    );
    let mut control_command = Command::new(&control_argv[0]);
    control_command
        .args(&control_argv[1..])
        .descriptor_policy(DescriptorPolicy::Explicit)
        .fallback(SpawnFallback::ReturnError);
    let output = control_command
        .spawn()
        .expect("spawn unrestricted credential control")
        .wait_with_output()
        .await
        .expect("wait for credential control");
    assert!(
        output.status.success(),
        "unprotected file should be readable"
    );
    assert_eq!(output.stdout, b"synthetic-original\n");
    file.seek(SeekFrom::Start(0))
        .expect("rewind shared descriptor after control");
    assert_eq!(file.stream_position().expect("inspect original offset"), 0);

    let script = r#"
set -eu
protected=$1 alias=$2 sibling=$3 fd=$4 independently_denied=$5 physical_alias=$6
test "$0" = "-DCODEX_CREDENTIAL_FILE_0=child-argument"
printf 'ready\n'
IFS= read -r go
test "$go" = go
if /bin/cat "$protected" >/dev/null 2>&1; then exit 11; fi
if /bin/cat "$alias" >/dev/null 2>&1; then exit 12; fi
if /bin/cat "$independently_denied" >/dev/null 2>&1; then exit 15; fi
if eval "IFS= read -r leaked <&$fd" 2>/dev/null; then exit 13; fi
test "$(/bin/cat "$sibling")" = sibling
printf 'updated\n' > "$sibling"
if /bin/ln "$sibling" "$sibling.link" 2>/dev/null; then exit 14; fi
printf 'phase-one\n'
IFS= read -r go
test "$go" = go
if /bin/cat "$alias" >/dev/null 2>&1; then exit 16; fi
if /bin/cat "$physical_alias" >/dev/null 2>&1; then exit 17; fi
if /bin/cat "$protected" >/dev/null 2>&1; then exit 18; fi
test "$(/bin/cat "$sibling")" = updated
printf 'passed\n'
"#;
    let args = vec![
        "-DCODEX_CREDENTIAL_FILE_0=child-argument".to_string(),
        protected.to_string_lossy().into_owned(),
        alias.to_string_lossy().into_owned(),
        sibling.to_string_lossy().into_owned(),
        raw_fd.to_string(),
        independently_denied.to_string_lossy().into_owned(),
        dir.path()
            .canonicalize()
            .expect("resolve fixture directory")
            .join("alias")
            .to_string_lossy()
            .into_owned(),
    ];
    let mut argv = command_for(dir.path(), script, &args);
    protect_credential_files(&mut argv, std::slice::from_ref(&alias))
        .expect("protect credential path");
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(dir.path())
        .descriptor_policy(DescriptorPolicy::Explicit)
        .fallback(SpawnFallback::ReturnError);
    let mut child = command.spawn().expect("spawn protected command");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe"));
    let mut ready = String::new();
    stdout.read_line(&mut ready).await.expect("read readiness");
    assert_eq!(ready, "ready\n");

    let replacement = dir.path().join("replacement");
    fs::write(&replacement, "synthetic-replacement\n").expect("write replacement");
    fs::rename(&replacement, &protected).expect("host replaces protected path");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(b"go\n")
        .await
        .expect("release child");
    let mut phase = String::new();
    stdout
        .read_line(&mut phase)
        .await
        .expect("read first phase");
    assert_eq!(phase, "phase-one\n");
    fs::remove_file(&alias).expect("host removes configured symlink");
    symlink(&sibling, &alias).expect("host retargets configured symlink");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(b"go\n")
        .await
        .expect("release second phase");
    let mut result = String::new();
    stdout.read_line(&mut result).await.expect("read result");
    let status = child.wait().await.expect("wait for child");
    assert!(status.success(), "protected command failed: {status}");
    assert_eq!(result, "passed\n");
    assert_eq!(file.stream_position().expect("inspect final offset"), 0);
    assert_eq!(
        fs::read_to_string(sibling).expect("read sibling"),
        "updated\n"
    );
}
