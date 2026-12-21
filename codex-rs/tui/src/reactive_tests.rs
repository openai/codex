#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use tokio::sync::oneshot;

#[tokio::test(start_paused = true)]
async fn bindings_share_work_and_keep_the_last_value_on_refresh_failure() {
    let (frames, mut draws) = FrameRequester::test_channel();
    let mut reads = Resources::default();
    let (send, recv) = oneshot::channel();
    let first = reads.bind("a", frames.clone(), async { Ok(recv.await.unwrap()) });
    let mut second = reads.bind("a", frames.clone(), async { unreachable!() });
    assert_eq!(first.snapshot(), None);
    send.send(42).unwrap();
    assert_eq!(second.ready().await, Ok(Arc::new(42)));
    draws.recv().await.unwrap();
    assert_eq!(first.snapshot(), Some(Arc::new(42)));
    tokio::time::advance(FRESH_FOR).await;
    let mut refresh = reads.bind("a", frames, async { Err("offline".into()) });
    assert_eq!(refresh.snapshot(), first.snapshot());
    assert_eq!(refresh.ready().await, Err("offline".into()));
    assert_eq!(refresh.snapshot(), first.snapshot());
}

#[tokio::test]
async fn clearing_detaches_old_results_and_changing_input_cancels_orphaned_reads() {
    let frames = FrameRequester::test_dummy();
    let mut reads = Resources::default();
    let (send, recv) = oneshot::channel();
    let mut old = reads.bind(
        /*key*/ 0,
        frames.clone(),
        async { Ok(recv.await.unwrap()) },
    );
    reads.clear();
    let mut new = reads.bind(/*key*/ 0, frames.clone(), async { Ok(2) });
    assert_eq!(new.ready().await, Ok(Arc::new(2)));
    send.send(1).unwrap();
    assert_eq!(old.ready().await, Ok(Arc::new(1)));
    assert_eq!(new.snapshot(), Some(Arc::new(2)));

    let (mut send, recv) = oneshot::channel();
    reads.bind(
        /*key*/ 1,
        frames.clone(),
        async { Ok(recv.await.unwrap()) },
    );
    reads.bind(/*key*/ 2, frames, async { Ok(3) });
    tokio::time::timeout(Duration::from_secs(1), send.closed())
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn guarded_refresh_retains_cached_history_until_revocation() {
    let cached = Some(Arc::new("cached"));
    for result in [Some(Ok(Arc::new("new"))), Some(Err("offline".into())), None] {
        let (frames, mut draws) = FrameRequester::test_channel();
        let (save, load) = oneshot::channel();
        let data = Resource::load(cached.clone(), FrameRequester::test_dummy(), async {
            load.await.unwrap()
        });
        let (tx, rx) = watch::channel(true);
        let mut view = data.guarded(frames, move || std::future::ready(*rx.borrow()));
        assert_eq!(view.snapshot(), None);
        let first_frame = tokio::time::timeout(FRESH_FOR, draws.recv());
        first_frame.await.unwrap().unwrap();
        assert_eq!(view.snapshot(), cached);
        if let Some(result) = result {
            save.send(result.clone()).unwrap();
            draws.recv().await.unwrap();
            assert_eq!(view.ready().await, result);
            assert_eq!(view.snapshot(), result.ok().or_else(|| cached.clone()));
        }
        tx.send(false).unwrap();
        draws.recv().await.unwrap();
        assert_eq!(view.snapshot(), None);
        assert!(view.ready().await.is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_progress_and_cancellation_do_not_require_ui_polls() -> color_eyre::Result<()> {
    let ui = std::thread::current().id();
    let (started, running) = oneshot::channel();
    let (mut release, wait) = oneshot::channel();
    let mut slot = Some(Task::spawn(async move {
        started.send(std::thread::current().id()).unwrap();
        wait.await.unwrap()
    }));
    let timeout = Duration::from_secs(5);
    assert_ne!(tokio::time::timeout(timeout, running).await??, ui);
    tokio::select! {
        biased;
        _ = Task::take(&mut slot) => panic!("work is still held"),
        _ = std::future::ready(()) => {}
    }
    assert!(!release.is_closed());
    slot = Some(Task::spawn(async { 42 }));
    tokio::time::timeout(timeout, release.closed()).await?;
    assert_eq!(Task::take(&mut slot).await, Some(42));
    assert_eq!(Task::take(&mut slot).await, None);
    Ok(())
}
