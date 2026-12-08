#![cfg(test)]
//! Exercise recovery when a child name is taken after the parent claim.

use super::create_children;
use codex_exec_server::LOCAL_FS;
use pretty_assertions::assert_eq;
use std::fs;
use std::io;

#[tokio::test]
async fn child_collision_keeps_the_claim_and_attempts_remaining_children() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?;
    fs::write(path.join("busy"), "original")?;
    let children = ["first", "busy", "last"].map(String::from).to_vec();
    assert!(!create_children(LOCAL_FS.as_ref(), &path, children).await?);
    assert!(path.join("first").is_dir());
    assert!(path.join("last").is_dir());
    assert_eq!(fs::read_to_string(path.join("busy"))?, "original");
    Ok(())
}
