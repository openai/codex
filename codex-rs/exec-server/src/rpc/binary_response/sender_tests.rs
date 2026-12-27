#![cfg(test)]
//! Check how readers share credit when streams start, finish or are canceled.

use super::MAX_BLOCK_BYTES;
use super::ResponseStreams;
use super::StreamControl;
use super::WINDOW;
use codex_exec_server_protocol::RequestId;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::rpc::RpcNotificationSender;

#[tokio::test(start_paused = true)]
async fn a_reader_can_finish_with_its_remaining_credit_after_others_join() {
    let streams = ResponseStreams::new(CancellationToken::new());
    let stream = streams.reserve(RequestId::Integer(0)).expect("reserve");
    let (tx, _rx) = mpsc::channel(WINDOW);
    let writer = RpcNotificationSender::new(tx);
    stream
        .send_body(
            &writer,
            3 * MAX_BLOCK_BYTES as u64,
            (0, Vec::new()),
            |(sent, mut others), block, _last| {
                if sent == 1 {
                    // The first block was consumed. The second now shares the
                    // window with three more readers, leaving three free slots.
                    streams.control(StreamControl::Consumed(0));
                    others.extend(
                        (1..4).map(|id| streams.reserve(RequestId::Integer(id)).expect("reserve")),
                    );
                }
                std::future::ready(Ok(((sent + 1, others), block)))
            },
        )
        .await
        .expect("the remaining bytes fit without another acknowledgment");
}

#[test_case::test_case(false; "on completion")]
#[test_case::test_case(true; "on cancellation")]
#[tokio::test]
async fn stream_wakes_when_another_reader_leaves(cancel: bool) {
    let streams = ResponseStreams::new(CancellationToken::new());
    let mut readers: Vec<_> = (0..4)
        .map(|id| streams.reserve(RequestId::Integer(id)).expect("reserve"))
        .collect();
    for _ in 0..WINDOW / 4 {
        drop(readers[0].next_block().await.expect("credit"));
    }
    let other = readers.pop().expect("fourth reader");
    let next = readers[0].next_block();
    tokio::pin!(next);
    assert!(futures::poll!(&mut next).is_pending());
    // A fourth reader leaving grants a fifth block without any acknowledgment.
    if cancel {
        // The canceled reader's task has not been polled yet.
        streams.control(StreamControl::Cancel(3));
    } else {
        drop(other);
    }
    assert!(matches!(
        futures::poll!(next),
        std::task::Poll::Ready(Ok(_))
    ));
}

#[test_case::test_case(WINDOW; "waiting for the reader")]
#[test_case::test_case(WINDOW / 4; "waiting for the writer")]
#[tokio::test]
async fn stream_rechecks_credit_after_other_readers_join(sent: usize) {
    let streams = ResponseStreams::new(CancellationToken::new());
    let mut queued = Vec::new();
    if sent < WINDOW {
        // A finished response can still occupy the rest of the outbound queue.
        let previous = streams.reserve(RequestId::Integer(-1)).expect("reserve");
        for _ in sent..WINDOW {
            queued.push(previous.next_block().await.expect("queued block"));
        }
    }
    let first = streams.reserve(RequestId::Integer(0)).expect("reserve");
    for _ in 0..sent {
        let slot = first.next_block().await.expect("single reader credit");
        if sent < WINDOW {
            queued.push(slot);
        }
    }
    let next = first.next_block();
    tokio::pin!(next);
    assert!(futures::poll!(&mut next).is_pending());
    let _others: Vec<_> = (1..4)
        .map(|id| streams.reserve(RequestId::Integer(id)).expect("reserve"))
        .collect();
    drop(queued);
    assert!(futures::poll!(&mut next).is_pending());
    for _ in 0..sent - WINDOW / 4 {
        streams.control(StreamControl::Consumed(0));
        assert!(futures::poll!(&mut next).is_pending());
    }
    streams.control(StreamControl::Consumed(0));
    assert!(matches!(
        futures::poll!(next),
        std::task::Poll::Ready(Ok(_))
    ));
}

// Hold all the tasks alive. The dispatcher has already received cancellation
// when the replacement arrives, even if the canceled task hasn't run again.
#[tokio::test]
async fn stream_cancellation_releases_capacity_immediately() {
    let streams = ResponseStreams::new(CancellationToken::new());
    let mut busy: Vec<_> = (0..4)
        .map(|id| streams.reserve(RequestId::Integer(id)).expect("reserve"))
        .collect();
    assert!(streams.reserve(RequestId::Integer(4)).is_err());
    streams.control(StreamControl::Cancel(0));
    let _replacement = streams.reserve(RequestId::Integer(5)).expect("replacement");
    drop(busy.remove(0));
    assert!(streams.reserve(RequestId::Integer(6)).is_err());
}
