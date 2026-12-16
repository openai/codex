#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn cleanup_uses_last_activity_for_both_files_in_each_run() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = open_dir(root.path())?;
    let mut active = Run::new();
    let mut crashed = Run::new();
    let now = SystemTime::now();
    let block = vec![b'a'; SEGMENT_BYTES];
    for run in [&mut active, &mut crashed] {
        run.write(&dir, &block, now)?;
        run.write(&dir, &block, now)?;
    }
    active.write(&dir, b"third", now)?;
    assert_eq!(
        segments(&dir)?,
        BTreeMap::from([(active.id, vec![2, 3]), (crashed.id, vec![1, 2])])
    );
    drop(crashed);
    dir.write("unrelated.log", "keep")?;
    active.heartbeat(&dir, now + HEARTBEAT * 2)?;
    cleanup(&dir, now + RETENTION + HEARTBEAT)?;
    assert_eq!(segments(&dir)?, BTreeMap::from([(active.id, vec![2, 3])]));
    assert_eq!(dir.read_to_string("unrelated.log")?, "keep");
    active.heartbeat(&dir, now + RETENTION * 2)?;
    cleanup(&dir, now + RETENTION * 2)?;
    active.write(&dir, b"awake", now + RETENTION * 2)?;
    assert_eq!(segments(&dir)?, BTreeMap::from([(active.id, vec![4])]));
    Ok(())
}

#[test]
fn failed_rotation_keeps_both_files() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = open_dir(root.path())?;
    let mut run = Run::new();
    let block = vec![b'x'; SEGMENT_BYTES];
    let now = SystemTime::now();
    run.write(&dir, &block, now)?;
    run.write(&dir, &block, now)?;
    let next = format!("{}.3.log", run.id);
    dir.create_dir(&next)?;
    assert!(run.write(&dir, b"retry", now).is_err());
    dir.remove_dir(&next)?;
    assert_eq!(segments(&dir)?, BTreeMap::from([(run.id, vec![1, 2])]));

    // Simulate an undeletable old segment, then release it before rotation.
    let old = format!("{}.1.log", run.id);
    dir.remove_file(&old)?;
    dir.create_dir(&old)?;
    run.write(&dir, b"third", now)?;
    run.write(&dir, b" still writable", now)?;
    assert_eq!(dir.read_to_string(next)?, "third still writable");
    dir.remove_dir(&old)?;
    dir.write(&old, "old")?;
    run.write(&dir, &block, now)?;
    assert_eq!(segments(&dir)?, BTreeMap::from([(run.id, vec![3, 4])]));
    Ok(())
}

#[cfg(unix)]
#[test]
fn new_log_root_is_private_and_existing_permissions_are_preserved() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir()?;
    let root = home.path().join("logs");
    open_dir(&root)?;
    assert_eq!(root.metadata()?.permissions().mode() & 0o777, 0o700);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750))?;
    open_dir(&root)?;
    assert_eq!(root.metadata()?.permissions().mode() & 0o777, 0o750);
    Ok(())
}
