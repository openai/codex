#![cfg(test)]
//! Catalog lock lifetimes and cancellation while a tool call is in flight.

use std::sync::Arc;

use assert_matches::assert_matches;
use futures::FutureExt;
use tokio::sync::watch;

use super::ClientToolCatalog;

#[tokio::test]
async fn live_calls_release_catalog_state_and_cancellation_unblocks_refresh() {
    let (_sender, updates) = watch::channel(/*init*/ None);
    let catalog = ClientToolCatalog::new(Vec::new(), /*meta*/ None, Some(updates));
    let snapshot = catalog.read(Arc::new).await;
    let mut fetching = Box::pin(catalog.refresh(std::future::pending, || Some(()), |_, _, ()| {}));
    assert!(futures::poll!(&mut fetching).is_pending());
    let mut call = Box::pin(catalog.run_with_snapshot(&snapshot, async |_permit| {
        std::future::pending::<()>().await
    }));
    assert!(futures::poll!(&mut call).is_pending());

    assert!(
        catalog.current.try_write().is_ok(),
        "a live call must release catalog state"
    );

    let fetched = std::cell::Cell::new(/*value*/ false);
    let refresh = catalog.refresh(
        || async {
            fetched.set(true);
            Ok((Vec::new(), None, ()))
        },
        || Some(()),
        |_, _, ()| {},
    );
    tokio::pin!(refresh);
    assert!(futures::poll!(&mut refresh).is_pending());
    assert!(!fetched.get(), "refreshes must fetch serially");
    drop(fetching);
    assert!(futures::poll!(&mut refresh).is_pending());
    assert!(fetched.get(), "fetch can finish while a call is running");
    drop(call);
    assert_matches!(refresh.now_or_never(), Some(Ok(Some(()))));
}

#[tokio::test]
async fn accepted_task_does_not_block_refresh_or_new_calls() {
    let catalog = ClientToolCatalog::new(Vec::new(), /*meta*/ None, /*updates*/ None);
    let snapshot = catalog.read(Arc::new).await;
    let accepted = tokio::sync::Notify::new();
    let task = catalog.run_with_snapshot(&snapshot, async |permit| {
        accepted.notified().await;
        drop(permit);
        std::future::pending::<()>().await
    });
    tokio::pin!(task);
    assert!(futures::poll!(&mut task).is_pending());
    let refresh = catalog.refresh(
        || async { Ok((Vec::new(), None, ())) },
        || Some(()),
        |_, _, ()| {},
    );
    tokio::pin!(refresh);
    assert!(futures::poll!(&mut refresh).is_pending());
    accepted.notify_one();
    assert!(futures::poll!(&mut task).is_pending());
    assert_matches!(refresh.now_or_never(), Some(Ok(Some(()))));
    let latest = catalog.read(Arc::new).await;
    let call = catalog.run_with_snapshot(&latest, async |_permit| {});
    assert_matches!(call.now_or_never(), Some(Some(())));
}

#[tokio::test]
async fn nested_call_can_run_after_an_equivalent_broadcast() {
    let (sender, updates) = watch::channel(/*init*/ None);
    let catalog = ClientToolCatalog::new(Vec::new(), /*meta*/ None, Some(updates));
    let snapshot = catalog.read(Arc::new).await;
    let outer = catalog.run_with_snapshot(&snapshot, async |_permit| {
        sender.send_replace(None);
        let latest = catalog.read(Arc::new).await;
        catalog
            .run_with_snapshot(&latest, async |_permit| {})
            .await
            .expect("current tools must be usable");
    });
    assert_matches!(outer.now_or_never(), Some(Some(())));
}
