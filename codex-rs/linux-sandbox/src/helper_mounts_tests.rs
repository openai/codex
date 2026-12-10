#![cfg(test)]

use super::*;

#[test]
fn rejects_a_different_bind_source_at_the_expected_mount_point() -> io::Result<()> {
    let root = Path::new("/");
    let stat = statx(rustix::fs::CWD, root, AtFlags::empty(), StatxFlags::MNT_ID)?;
    if mount_id(&stat).is_err() {
        return Ok(());
    }
    let metadata = fs::metadata(root)?;
    let checks = BTreeMap::from([(
        root,
        ExpectedMount::Bind {
            dev: metadata.dev(),
            ino: metadata.ino(),
            read_only: false,
        },
    )]);
    let mounts = VerifiedMounts::verify(&serde_json::to_vec(&checks)?)?;
    mounts.recheck()?;

    // The destination is a real mount, but the parent prepared a different source.
    let directory = tempfile::tempdir()?;
    let other = fs::metadata(directory.path())?;
    let changed = BTreeMap::from([(
        root,
        ExpectedMount::Bind {
            dev: other.dev(),
            ino: other.ino(),
            read_only: false,
        },
    )]);
    assert!(VerifiedMounts::verify(&serde_json::to_vec(&changed)?).is_err());
    Ok(())
}
