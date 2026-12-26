#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use std::io::Read;
use std::os::unix::fs::symlink;

#[test]
fn portal_failure_requests_fallback_but_user_cancellation_does_not() -> color_eyre::Result<()> {
    let signal = zbus::Message::signal("/request", "org.freedesktop.portal.Request", "Response")?;
    let changes = Changes {
        events: Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?,
        name: None,
    };
    for (code, expected) in [
        (0u32, Ok(())),
        (1, Ok(())),
        (2, Err("Desktop could not open file")),
    ] {
        let reply = signal
            .clone()
            .build(&(code, HashMap::<String, OwnedValue>::new()))?;
        assert_eq!(portal_outcome(&reply, &changes), expected);
    }
    assert_eq!(
        portal_outcome(&signal.build(&"invalid")?, &changes),
        Err(UNAVAILABLE)
    );
    Ok(())
}

#[tokio::test]
async fn file_descriptor_stays_bound_to_the_observed_file() -> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes #1.txt");
    let uri = PathUri::from_host_native_path(&path)?;
    std::fs::write(&path, "one")?;
    let file = LocalFile::inspect(&uri).await.expect("file");
    let mut guard = GuardedFile::open(&path, file).expect("descriptor");
    let changes = AsyncFd::new(guard.changes)?;
    let moved = dir.path().join("moved");
    std::fs::rename(&path, &moved)?;
    tokio::time::timeout(Duration::from_secs(2), Changes::wait(&changes)).await?;
    std::fs::write(&path, "two")?;
    let mut text = String::new();
    guard.file.read_to_string(&mut text)?;
    assert_eq!(text, "one");
    assert_eq!(GuardedFile::open(&path, file).err(), Some(CHANGED));
    let alias = dir.path().join("alias.txt");
    symlink(&moved, &alias)?;
    let original = LocalFile::inspect(&PathUri::from_host_native_path(moved)?)
        .await
        .expect("moved");
    assert_eq!(GuardedFile::open(&alias, original).err(), Some(CHANGED));
    Ok(())
}

#[tokio::test]
async fn folder_guard_ignores_child_writes_and_detects_a_replacement() -> color_eyre::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir()?;
    let path = root.path().join("folder");
    std::fs::create_dir(&path)?;
    let metadata = path.metadata()?;
    let folder = LocalFile::folder((metadata.dev(), metadata.ino()));
    let guard = GuardedFile::open(&path, folder).expect("folder descriptor");
    std::fs::write(path.join("notes.txt"), "new")?;
    assert_eq!(
        guard.changes.changed().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let sibling = root.path().join("sibling");
    std::fs::create_dir(&sibling)?;
    std::fs::remove_dir(sibling)?;
    assert_eq!(guard.changes.check_current(), Ok(()));
    // More than one batch precedes the change queued during portal submission.
    for i in 0..150 {
        let sibling = root.path().join(format!("other-{i}"));
        std::fs::create_dir(&sibling)?;
        std::fs::remove_dir(sibling)?;
    }
    std::fs::remove_file(path.join("notes.txt"))?;
    std::fs::remove_dir(&path)?;
    std::fs::create_dir(&path)?;
    let changes = AsyncFd::new(guard.changes)?;
    tokio::select! {
        biased;
        _ = Changes::wait(&changes) => {},
        _ = std::future::ready(()) => panic!("portal response beat a queued removal"),
    }
    assert_eq!(GuardedFile::open(&path, folder).err(), Some(CHANGED));

    let metadata = path.metadata()?;
    let folder = LocalFile::folder((metadata.dev(), metadata.ino()));
    let guard = GuardedFile::open(&path, folder).expect("recreated folder");
    let changes = AsyncFd::new(guard.changes)?;
    let mut waiting = std::pin::pin!(Changes::wait(&changes));
    assert!(futures::poll!(&mut waiting).is_pending());
    let replacement = root.path().join("new");
    std::fs::create_dir(&replacement)?;
    std::fs::rename(replacement, &path)?;
    // The portal response can be ready before the reactor wakes the pending wait.
    let reply = zbus::Message::signal("/request", "org.freedesktop.portal.Request", "Response")?
        .build(&(0u32, HashMap::<String, OwnedValue>::new()))?;
    let result = tokio::select! {
        biased;
        _ = waiting => Err(CHANGED),
        () = std::future::ready(()) => portal_outcome(&reply, changes.get_ref()),
    };
    assert_eq!(result, Err(CHANGED));
    Ok(())
}

#[tokio::test]
async fn moving_a_resolved_ancestor_invalidates_the_guard_but_sibling_edits_do_not()
-> color_eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let output = dir.path().join("output");
    let alias = dir.path().join("current");
    std::fs::create_dir_all(output.join("assets"))?;
    symlink(&output, &alias)?;
    let path = alias.join("assets/image #1.txt");
    std::fs::write(&path, "original")?;
    let uri = PathUri::from_host_native_path(&path)?;
    let file = LocalFile::inspect(&uri).await.expect("file");
    let mut guard = GuardedFile::open(&path, file).expect("descriptor");
    std::fs::write(output.join("assets/other.txt"), "unrelated")?;
    assert_eq!(
        guard.changes.changed().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    std::fs::rename(&output, dir.path().join("old"))?;
    std::fs::create_dir_all(output.join("assets"))?;
    std::fs::write(&path, "replacement")?;
    assert!(guard.changes.changed()?);
    let mut text = String::new();
    guard.file.read_to_string(&mut text)?;
    assert_eq!(text, "original");
    assert_eq!(std::fs::read_to_string(path)?, "replacement");
    Ok(())
}
