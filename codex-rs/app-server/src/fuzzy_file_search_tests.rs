#![cfg(test)]

//! Disconnect must reach the blocking worker even when nobody awaits its result.

use super::run_search_worker;
use std::pin::pin;
use std::sync::atomic::Ordering;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[test]
fn disconnect_signals_active_search_and_skips_queued_search() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(/*val*/ 1)
        .build()?;
    runtime.block_on(async {
        let disconnect = CancellationToken::new();
        let (started, running) = oneshot::channel();
        let (release, blocked) = oneshot::channel();
        let (observed, cancelled) = oneshot::channel();
        let mut active = pin!(run_search_worker(
            &disconnect,
            Default::default(),
            move |flag| {
                let _ = started.send(());
                blocked.blocking_recv()?;
                let _ = observed.send(flag.load(Ordering::Relaxed));
                Ok(Vec::new())
            }
        ));
        assert!(futures::poll!(&mut active).is_pending());
        running.await?;

        // The active search holds the only worker until both requests disconnect.
        let (started, queued_started) = oneshot::channel();
        let mut queued = pin!(run_search_worker(
            &disconnect,
            Default::default(),
            move |_| {
                let _ = started.send(());
                Ok(Vec::new())
            }
        ));
        assert!(futures::poll!(&mut queued).is_pending());
        disconnect.cancel();
        assert!(futures::poll!(&mut active).is_ready());
        // Let the queued worker run before its handler can copy the disconnect
        // signal to the search's cancellation flag.
        let _ = release.send(());
        assert!(cancelled.await?);
        assert!(queued_started.await.is_err());
        assert!(futures::poll!(&mut queued).is_ready());
        Ok(())
    })
}
