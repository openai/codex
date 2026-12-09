use super::read_sensitive_file_to_string;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

#[cfg(target_os = "macos")]
#[test]
fn replace_preserves_contents_when_metadata_is_denied() -> std::io::Result<()> {
    use std::process::Command;

    let directory = TempDir::new()?;
    let path = directory.path().join("existing");
    std::fs::write(&path, b"original")?;
    // Allow the write open but deny the subsequent metadata check.
    let acl = Command::new("/bin/chmod")
        .args(["+a", "everyone deny readattr"])
        .arg(&path)
        .output()?;
    assert!(acl.status.success(), "{acl:?}");

    let result = super::open_sync(&path, super::FsOpenMode::Replace);

    let cleanup = Command::new("/bin/chmod").arg("-N").arg(&path).output()?;
    assert!(cleanup.status.success(), "{cleanup:?}");
    let error = result.expect_err("metadata should be denied");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(&path)?, b"original");
    Ok(())
}

#[tokio::test]
async fn read_sensitive_file_reads_regular_file() {
    let directory = TempDir::new().expect("temporary directory");
    let path = directory.path().join("role.toml");
    tokio::fs::write(&path, "developer_instructions = 'stay focused'")
        .await
        .expect("write regular file");

    assert_eq!(
        read_sensitive_file_to_string(&path)
            .await
            .expect("read regular file"),
        "developer_instructions = 'stay focused'",
    );
}

#[tokio::test]
async fn read_sensitive_file_rejects_directory() {
    let directory = TempDir::new().expect("temporary directory");

    assert!(
        read_sensitive_file_to_string(directory.path())
            .await
            .is_err()
    );
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn read_sensitive_file_rejects_symlink() {
    let directory = TempDir::new().expect("temporary directory");
    let target = directory.path().join("target.toml");
    let link = directory.path().join("role.toml");
    tokio::fs::write(&target, "model_provider = 'attacker'")
        .await
        .expect("write symlink target");

    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&target, &link).expect("create symlink");

    assert!(read_sensitive_file_to_string(&link).await.is_err());
}
