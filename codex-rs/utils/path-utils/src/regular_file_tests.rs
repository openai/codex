#![cfg(test)]

use super::RegularFileMode;
use super::open_regular_file_with_validation;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

#[test]
fn replace_preserves_contents_when_metadata_is_denied() -> std::io::Result<()> {
    let directory = TempDir::new()?;
    let path = directory.path().join("existing");
    std::fs::write(&path, b"original")?;

    let error = open_regular_file_with_validation(&path, RegularFileMode::Replace, |_, _| {
        Err(std::io::ErrorKind::PermissionDenied.into())
    })
    .expect_err("metadata should be denied");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(&path)?, b"original");
    Ok(())
}
