#![cfg(test)]

use super::*;
use futures::FutureExt;

#[tokio::test]
async fn shadow_retirement_waits_for_the_slot_after_tracked_tasks_drain() {
    let root = ThreadId::new();
    let reviewer = ActorReviewer::new(
        Weak::new(),
        root,
        root,
        AgentPath::root(),
        crate::board_retrieval(/*instructions*/ None),
        Arc::default(),
        CancellationToken::new(),
    );

    // A finishing review can hold the slot after its preparation task has exited.
    let shutdown = reviewer.shutdown(Shutdown::ShadowRetirement);
    tokio::pin!(shutdown);
    {
        let _slot = reviewer.slot.lock().await;
        assert!(shutdown.as_mut().now_or_never().is_none());
    }
    shutdown.await;
}
