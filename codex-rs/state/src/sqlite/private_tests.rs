#![cfg(test)]
//! Tests private SQLite file publication and macOS permissions that override Unix mode bits.

use super::PrivateDbPath;
use pretty_assertions::assert_eq;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::sync::Barrier;

#[test]
fn concurrent_creators_publish_one_private_file() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let directory = home.path().join("private");
    let path = directory.join("db.sqlite");
    let start = Barrier::new(2);
    let create = || {
        start.wait();
        let db = PrivateDbPath::open(path.clone(), /*create*/ true)?;
        fs::metadata(db.path)
    };
    std::thread::scope(|scope| {
        let other = scope.spawn(create);
        let file = create()?;
        assert_eq!(file.ino(), other.join().unwrap()?.ino());
        assert_eq!(file.mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(directory)?.count(), 1);
        Ok(())
    })
}

#[cfg(target_os = "macos")]
#[test]
fn acl_grants_block_creation_and_reopening() -> io::Result<()> {
    for create in [true, false] {
        let home = tempfile::tempdir()?;
        let path = home.path().join("private/db.sqlite");
        let (target, acl) = if create {
            (
                home.path(),
                "everyone allow list,search,directory_inherit,only_inherit",
            )
        } else {
            PrivateDbPath::open(path.clone(), /*create*/ true)?;
            (path.as_path(), "everyone allow read")
        };
        let result = std::process::Command::new("/bin/chmod")
            .args(["+a", acl])
            .arg(target)
            .output()?;
        assert!(result.status.success(), "{result:?}");
        assert!(
            PrivateDbPath::open(path.clone(), create)
                .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        );
        assert_eq!(path.try_exists()?, !create);
    }
    Ok(())
}
