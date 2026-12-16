#![cfg(test)]

use super::*;
use futures::FutureExt;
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
    // An unusable newest entry must not make the previous pair expire.
    cleanup(&dir, now + RETENTION * 2)?;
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

#[tokio::test]
async fn feedback_shares_space_across_recent_runs_without_following_links() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = open_dir(root.path())?;
    let mut runs = Vec::new();
    for _ in 0..5 {
        let mut run = Run::new();
        let line = "x".repeat(SEGMENT_BYTES - 4) + "tail";
        run.write(&dir, line.as_bytes(), SystemTime::now())?;
        run.write(&dir, line.as_bytes(), SystemTime::now())?;
        runs.push(run);
    }
    dir.write(format!("{}.1.log", Uuid::new_v4()), b"intact\n\xe2\x82")?;
    for _ in 0..5 {
        dir.write(format!("{}.1.log", Uuid::new_v4()), b"")?;
    }
    dir.create_dir(format!("{}.3.log", runs[0].id))?;
    dir.write("unrelated.log", "private")?;
    dir.hard_link("unrelated.log", &dir, format!("{}.1.log", Uuid::new_v4()))?;
    #[cfg(unix)]
    dir.symlink("unrelated.log", format!("{}.1.log", Uuid::new_v4()))?;
    let stale = dir.create(format!("{}.1.log", Uuid::new_v4()))?.into_std();
    (&stale).write_all(b"expired")?;
    stale.set_modified(SystemTime::now() - RETENTION - HEARTBEAT)?;
    drop(stale);
    let source = Arc::new(Mutex::new(root.path().to_path_buf()));
    {
        let _lock = source.try_lock().unwrap();
        assert_eq!(
            recent_logs(Arc::clone(&source)).now_or_never(),
            Some(Vec::new())
        );
    }
    let logs = String::from_utf8(recent_logs(source).await).unwrap();
    assert!(logs.len() <= FEEDBACK_BYTES);
    for run in runs {
        for index in 1..=2 {
            assert!(logs.contains(&format!("{}.{index}.log", run.id)));
        }
    }
    assert_eq!(logs.matches("tail").count(), 10);
    assert!(logs.contains("intact\n\u{fffd}"));
    assert!(!logs.contains("private"));
    assert!(!logs.contains("expired"));
    Ok(())
}
