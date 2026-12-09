#![cfg(test)]

//! Regression tests for cleanup when one stale helper directory fails.

use super::LOCK_FILENAME;
use super::janitor_cleanup;
use pretty_assertions::assert_eq;
use std::fs;
use std::io;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;

/// An invalid lock file should leave that directory alone and allow cleanup to continue.
#[test]
fn janitor_keeps_cleaning_after_a_lock_error() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    for name in ["one", "two", "three"] {
        fs::create_dir(root.path().join(name))?;
    }

    // Use the filesystem's iteration order to put the failure before the good entries.
    let mut entries = fs::read_dir(root.path())?;
    let broken = entries
        .next()
        .transpose()?
        .expect("first helper directory")
        .path();
    fs::create_dir(broken.join(LOCK_FILENAME))?;
    for entry in entries {
        let path = entry?.path();
        fs::File::create(path.join(LOCK_FILENAME))?;
        fs::write(path.join("helper"), b"stale helper")?;
    }

    assert!(janitor_cleanup(root.path()).is_err());
    let remaining = fs::read_dir(root.path())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<PathBuf>>>()?;
    assert_eq!(remaining, vec![broken]);
    Ok(())
}

/// Windows cleanup should still remove the other directory when a helper is in use.
#[test]
#[cfg(windows)]
fn janitor_keeps_cleaning_after_a_removal_error() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("one"))?;
    fs::create_dir(root.path().join("two"))?;
    let mut entries = fs::read_dir(root.path())?;
    let blocked = entries
        .next()
        .transpose()?
        .expect("first helper directory")
        .path();
    let stale = entries
        .next()
        .transpose()?
        .expect("second helper directory")
        .path();
    fs::File::create(blocked.join(LOCK_FILENAME))?;
    fs::File::create(stale.join(LOCK_FILENAME))?;

    let helper = blocked.join("helper.bat");
    let held_helper = fs::File::options()
        .write(true)
        .create_new(true)
        .share_mode(/*val*/ 0)
        .open(&helper)?;

    assert!(janitor_cleanup(root.path()).is_err());

    drop(held_helper);
    assert!(helper.is_file());
    assert!(!stale.exists());
    Ok(())
}

/// Windows cleanup must skip a helper directory whose owner has opened the lock file.
#[test]
#[cfg(windows)]
fn janitor_skips_dirs_with_open_lock_before_the_owner_locks_it() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("initializing");
    fs::create_dir(&dir)?;
    let lock_file = fs::File::create(dir.join(LOCK_FILENAME))?;

    janitor_cleanup(root.path())?;

    assert!(dir.is_dir());
    lock_file.try_lock()?;
    drop(lock_file);

    janitor_cleanup(root.path())?;
    assert!(!dir.exists());
    Ok(())
}
