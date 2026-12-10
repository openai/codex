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
