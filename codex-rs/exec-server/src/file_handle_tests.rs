//! Exercises capacity cleanup and progress without relying on I/O timing.

use std::future::pending;
use std::future::ready;
use std::io;
use std::io::Write;
use std::task::Poll;

use anyhow::Result;
use pretty_assertions::assert_eq;
use tokio::fs::File;
use tokio::sync::oneshot;

use super::FileHandleManager;
use super::FileReadBlock;
use super::MAX_OPEN_FILES;
use crate::fs_helper::FsHelperOpenMode;
use crate::regular_file;

/// A stalled open must let unrelated handles open and read without waiting for it.
#[tokio::test]
async fn stalled_open_does_not_block_other_handles() -> Result<()> {
    let manager = FileHandleManager::default();
    let mut stalled = Box::pin(manager.reserve("stalled".to_string())?.open(pending()));
    assert!(futures::poll!(stalled.as_mut()).is_pending());

    let mut other = Box::pin(
        manager
            .reserve("other".to_string())?
            .open(ready(Ok(File::from_std(tempfile::tempfile()?)))),
    );
    let Poll::Ready(result) = futures::poll!(other.as_mut()) else {
        anyhow::bail!("an unrelated open was blocked by the stalled open");
    };
    assert_eq!(result?, "other");
    manager.read_block("other", /*offset*/ 0, /*len*/ 1).await?;
    Ok(())
}

/// A close acknowledged during an open must prevent that open from installing a handle later.
#[tokio::test]
async fn close_cancels_pending_open() -> Result<()> {
    let manager = FileHandleManager::default();
    let (send, receive) = oneshot::channel();
    let mut open = Box::pin(
        manager
            .reserve("pending".to_string())?
            .open(async { receive.await.map_err(io::Error::other) }),
    );
    assert!(futures::poll!(open.as_mut()).is_pending());
    manager.close("pending");
    assert!(
        manager
            .read_block("pending", /*offset*/ 0, /*len*/ 1)
            .await
            .is_err()
    );
    let replacement = manager.reserve("pending".to_string())?;
    send.send(File::from_std(tempfile::tempfile()?)).unwrap();
    assert!(open.await.is_err());
    replacement
        .open(ready(Ok(File::from_std(tempfile::tempfile()?))))
        .await?;
    assert_eq!(
        manager
            .read_block("pending", /*offset*/ 0, /*len*/ 1)
            .await?,
        FileReadBlock {
            bytes: Vec::new(),
            eof: true
        }
    );
    Ok(())
}

/// Closing a queued open frees its slot immediately. A started open keeps it until I/O finishes.
#[tokio::test]
async fn closed_open_holds_capacity_until_it_finishes() -> Result<()> {
    let manager = FileHandleManager::default();
    let _queued = (0..MAX_OPEN_FILES)
        .map(|index| manager.reserve(index.to_string()))
        .collect::<io::Result<Vec<_>>>()?;
    manager.close("0");
    let (send, receive) = oneshot::channel();
    let mut open = Box::pin(
        manager
            .reserve("started".to_string())?
            .open(async { receive.await.map_err(io::Error::other) }),
    );
    assert!(futures::poll!(open.as_mut()).is_pending());
    manager.close("started");
    let error = manager
        .reserve("overflow".to_string())
        .err()
        .expect("the closed open is still running");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    send.send(File::from_std(tempfile::tempfile()?)).unwrap();
    assert!(open.await.is_err());
    manager.reserve("next".to_string())?;
    Ok(())
}

/// A cancelled replace must finish truncating before the caller can retry after its error.
#[test]
fn cancelled_replace_cannot_truncate_a_retry() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let manager = FileHandleManager::default();
        let file = tempfile::NamedTempFile::new()?;
        // Occupy the only worker so the real filesystem open queues before close.
        let (release, wait) = oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || wait.blocking_recv());
        let mut open = Box::pin(
            manager
                .reserve("old".to_string())?
                .open(regular_file::open(file.path(), FsHelperOpenMode::Replace)),
        );
        assert!(futures::poll!(open.as_mut()).is_pending());
        manager.close("old");
        assert!(futures::poll!(open.as_mut()).is_pending());
        release.send(()).unwrap();
        worker.await??;
        assert!(open.await.is_err());

        manager
            .reserve("retry".to_string())?
            .open(regular_file::open(file.path(), FsHelperOpenMode::Replace))
            .await?;
        manager
            .write_block("retry", /*offset*/ 0, b"retry".to_vec())
            .await?;
        assert_eq!(std::fs::read(file.path())?, b"retry");
        Ok(())
    })
}

/// Failed and cancelled opens must free capacity for reuse.
#[test_case::test_case(true; "cancelled")]
#[test_case::test_case(false; "failed")]
#[tokio::test]
async fn unfinished_opens_release_capacity(cancelled: bool) -> Result<()> {
    let manager = FileHandleManager::default();
    for _ in 0..=MAX_OPEN_FILES {
        let mut open = Box::pin(manager.reserve("reused".to_string())?.open(async {
            if cancelled {
                pending::<()>().await;
            }
            Err(io::Error::other("open failed"))
        }));
        let result = futures::poll!(open.as_mut());
        if cancelled {
            assert!(result.is_pending());
        } else {
            let Poll::Ready(Err(error)) = result else {
                anyhow::bail!("the open error must reach the caller");
            };
            assert_eq!(error.kind(), io::ErrorKind::Other);
        }
        drop(open);
    }
    Ok(())
}

/// Closing an entry frees capacity even while an operation retains its file descriptor.
#[tokio::test]
async fn close_releases_capacity_while_the_file_is_still_in_use() -> Result<()> {
    let manager = FileHandleManager::default();
    let file = tempfile::tempfile()?;
    for index in 0..MAX_OPEN_FILES {
        manager
            .reserve(index.to_string())?
            .open(ready(Ok(File::from_std(file.try_clone()?))))
            .await?;
    }
    let retained = manager.get("0")?;
    manager.close("0");
    manager
        .reserve("next".to_string())?
        .open(ready(Ok(File::from_std(file))))
        .await?;
    drop(retained);
    Ok(())
}

/// An accepted open owns its ID until it fails, is closed, or finishes.
#[tokio::test]
async fn concurrent_opens_reject_duplicate_ids_without_replacing_the_file() -> Result<()> {
    let manager = FileHandleManager::default();
    let (send, receive) = oneshot::channel();
    let mut pending_open = Box::pin(
        manager
            .reserve("shared".to_string())?
            .open(async { receive.await.map_err(io::Error::other) }),
    );
    assert!(futures::poll!(pending_open.as_mut()).is_pending());

    let mut file = tempfile::tempfile()?;
    file.write_all(b"first")?;
    let error = manager
        .reserve("shared".to_string())
        .err()
        .expect("duplicate ID");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    send.send(File::from_std(file))
        .map_err(|_| anyhow::anyhow!("the pending open dropped its receiver"))?;
    assert_eq!(pending_open.await?, "shared");
    assert_eq!(
        manager
            .read_block("shared", /*offset*/ 0, /*len*/ 6)
            .await?,
        FileReadBlock {
            bytes: b"first".to_vec(),
            eof: true,
        }
    );
    Ok(())
}
