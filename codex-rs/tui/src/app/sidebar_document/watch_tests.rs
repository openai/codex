#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use pretty_assertions::assert_ne;

#[test]
fn listing_holds_the_deleted_directory_until_the_tab_releases_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("reports");
    std::fs::create_dir(&path)?;
    let (_refresh, pending) = watch::channel(());
    let (status, DocumentContent::Directory(identity, _)) = read_directory(&path, pending)? else {
        panic!("expected a folder")
    };
    std::fs::remove_dir(&path)?;
    std::fs::create_dir(&path)?;
    let current = path.metadata()?;
    assert_ne!((current.dev(), current.ino()), identity);
    let Status::Listed { _directory: listed } = status else {
        panic!("missing directory handle")
    };
    let original = listed.dir_metadata()?;
    assert_eq!((original.dev(), original.ino()), identity);
    Ok(())
}
