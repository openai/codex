#![cfg(test)]
//! Check admission and cancellation while blocking file operations are in flight.

use std::sync::Arc;
use std::time::Duration;

use pretty_assertions::assert_eq;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::FileReadIo;
use crate::rpc::internal_error;

#[tokio::test(start_paused = true)]
async fn waiting_for_file_io_uses_the_stream_capacity_timeout() {
    let io = FileReadIo(Arc::new(Semaphore::new(/*permits*/ 0)));
    let result = timeout(Duration::from_secs(31), io.run(async { Ok(()) }))
        .await
        .expect("a stalled worker must not block another reader for the full stream lifetime");
    assert_eq!(
        result,
        Err(internal_error("response stream stalled".into()))
    );
}

#[tokio::test]
async fn canceled_file_operation_keeps_its_slot_until_the_worker_returns() {
    let io = FileReadIo(Arc::new(Semaphore::new(/*permits*/ 1)));
    let reconnect = io.clone();
    let (started, running) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    {
        let operation = io.run(async move {
            tokio::task::spawn_blocking(move || {
                started.send(()).expect("signal start");
                let _ = paused.blocking_recv();
            })
            .await
            .expect("blocking read");
            Ok(())
        });
        tokio::pin!(operation);
        tokio::select! {
            result = &mut operation => panic!("unexpected completion: {result:?}"),
            result = running => result.expect("worker started"),
        }
        // Cancel the request while its blocking work is still in flight.
    }
    assert_eq!(io.0.available_permits(), 0);
    let replacement = reconnect.run(async { Ok(()) });
    tokio::pin!(replacement);
    assert!(futures::poll!(&mut replacement).is_pending());
    resume.send(()).expect("resume");
    timeout(Duration::from_secs(5), replacement)
        .await
        .expect("released I/O slot")
        .expect("replacement completed");
}
