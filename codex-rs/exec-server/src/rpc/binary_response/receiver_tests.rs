#![cfg(test)]
//! Test the ordered RPC reader at cancellation and incomplete transfer boundaries.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCResponse;
use codex_exec_server_protocol::RequestId;
use futures::StreamExt;
use futures::TryStreamExt;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::ExecServerError;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcTransport;
use crate::rpc::RpcClient;
use crate::rpc::RpcNotificationSender;
use crate::rpc::RpcServerOutboundMessage;
use crate::rpc::binary_response::BinaryFrame;
use crate::rpc::binary_response::BinaryResponse;
use crate::rpc::binary_response::MAX_BLOCK_BYTES;
use crate::rpc::binary_response::ResponseStreams;
use crate::rpc::binary_response::STREAM_CONTROL_METHOD;
use crate::rpc::binary_response::WINDOW;

// This example RPC takes arbitrary parameters and returns binary data.
type Body = futures::stream::BoxStream<'static, std::io::Result<Bytes>>;

async fn request_bytes(rpc: Arc<RpcClient>) -> Result<(u64, Body), ExecServerError> {
    let response = rpc
        .call_binary(
            "example/bytes",
            serde_json::json!({"key": "sample"}),
            CancellationToken::new(),
        )
        .await?;
    match response {
        BinaryResponse::Data((size, stream)) => Ok((size, stream.boxed())),
        BinaryResponse::Reply(_) => Err(ExecServerError::Protocol("expected binary body".into())),
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_stream_requests_have_bounded_admission() -> anyhow::Result<()> {
    let (outgoing_tx, _outgoing) = mpsc::channel(/*buffer*/ 1);
    let (_incoming, incoming_rx) = mpsc::channel(/*buffer*/ 1);
    let (_disconnected, disconnected_rx) = watch::channel(/*init*/ false);
    let (client, _events) = RpcClient::new(JsonRpcConnection {
        outgoing_tx,
        incoming_rx,
        disconnected_rx,
        task_handles: Vec::new(),
        transport: JsonRpcTransport::Plain,
    });
    let client = Arc::new(client);
    let start = || Box::pin(request_bytes(Arc::clone(&client)));
    // The first open waits for a reply. All others are stuck sending.
    let mut opens = Vec::new();
    for _ in 0..4 {
        let mut open = start();
        assert!(futures::poll!(&mut open).is_pending());
        opens.push(open);
    }
    let mut extra = start();
    let result = futures::poll!(&mut extra);
    assert_eq!(client.pending_request_count().await, 4);
    assert!(matches!(
        result,
        std::task::Poll::Ready(Err(ExecServerError::Protocol(_)))
    ));
    // Dropping a blocked send admits a replacement and releases its pending ID.
    drop(opens.pop());
    assert_eq!(client.pending_request_count().await, 3);
    let mut next = start();
    assert!(futures::poll!(&mut next).is_pending());
    assert_eq!(client.pending_request_count().await, 4);
    drop(next);
    for open in opens {
        assert!(matches!(
            timeout(Duration::from_secs(601), open).await,
            Ok(Err(ExecServerError::RpcTimedOut { .. }))
        ));
    }
    assert_eq!(client.pending_request_count().await, 0);
    Ok(())
}

struct PendingResponse {
    rpc: Arc<RpcClient>,
    id: i64,
    opening: JoinHandle<Result<(u64, Body), ExecServerError>>,
    incoming: mpsc::Sender<JsonRpcConnectionEvent>,
    outgoing: mpsc::Receiver<JSONRPCMessage>,
    writer: mpsc::Sender<JSONRPCMessage>,
    disconnected: watch::Sender<bool>,
}

// Start a real RPC reader with one writer slot and room for a block and
// terminal reply, so each test can choose the exact order of events.
async fn pending_response() -> anyhow::Result<PendingResponse> {
    let (outgoing_tx, mut outgoing) = mpsc::channel(/*buffer*/ 1);
    let writer = outgoing_tx.clone();
    let (incoming, incoming_rx) = mpsc::channel(/*buffer*/ 2);
    let (disconnected, disconnected_rx) = watch::channel(/*init*/ false);
    let (rpc, _events) = RpcClient::new(JsonRpcConnection {
        outgoing_tx,
        incoming_rx,
        disconnected_rx,
        task_handles: Vec::new(),
        transport: JsonRpcTransport::Plain,
    });
    let rpc = Arc::new(rpc);
    let opening = tokio::spawn(request_bytes(Arc::clone(&rpc)));
    let id = read_request_id(&mut outgoing).await?;
    Ok(PendingResponse {
        rpc,
        id,
        opening,
        incoming,
        outgoing,
        writer,
        disconnected,
    })
}

async fn read_request_id(outgoing: &mut mpsc::Receiver<JSONRPCMessage>) -> anyhow::Result<i64> {
    let Some(JSONRPCMessage::Request(request)) = outgoing.recv().await else {
        anyhow::bail!("missing stream request");
    };
    assert_eq!(request.method, "example/bytes");
    assert_eq!(request.params, Some(serde_json::json!({"key": "sample"})));
    let RequestId::Integer(id) = request.id else {
        anyhow::bail!("non-integer stream ID");
    };
    Ok(id)
}

fn block(id: i64, size: Option<u64>) -> JsonRpcConnectionEvent {
    JsonRpcConnectionEvent::Binary(BinaryFrame {
        id,
        content_length: size,
        data: Bytes::from_static(b"x"),
    })
}

fn success(id: i64) -> JsonRpcConnectionEvent {
    JsonRpcConnectionEvent::message(JSONRPCMessage::Response(JSONRPCResponse {
        id: RequestId::Integer(id),
        result: serde_json::Value::Null,
    }))
}

#[test_case::test_case(1, &[]; "empty response")]
#[test_case::test_case(1, &[1]; "small response")]
#[test_case::test_case(1, &[8 * 1024, 1]; "just over the first block")]
#[test_case::test_case(1, &[
    8 * 1024, 8 * 1024, 16 * 1024, 32 * 1024, 64 * 1024, 128 * 1024, 256 * 1024,
    MAX_BLOCK_BYTES, 1,
]; "grow to full blocks")]
#[test_case::test_case(1, &[MAX_BLOCK_BYTES; WINDOW]; "a full window needs no extra credit")]
#[test_case::test_case(4, &[MAX_BLOCK_BYTES; WINDOW / 4]; "a full share needs no extra credit")]
#[test_case::test_case(4, &[
    8 * 1024, MAX_BLOCK_BYTES, MAX_BLOCK_BYTES, MAX_BLOCK_BYTES - 8 * 1024,
]; "one spare credit")]
#[tokio::test(start_paused = true)]
async fn binary_rpc_round_trip(readers: i64, expected: &[usize]) -> anyhow::Result<()> {
    let size = expected.iter().sum::<usize>();
    let PendingResponse {
        id,
        opening,
        incoming,
        ..
    } = pending_response().await?;
    let streams = ResponseStreams::new(CancellationToken::new());
    let stream = streams
        .reserve(RequestId::Integer(id))
        .expect("reserve response");
    // Withhold all acknowledgments until the response fits in this reader's share.
    let _others: Vec<_> = (1..readers)
        .map(|i| {
            streams
                .reserve(RequestId::Integer(id + i))
                .expect("reserve")
        })
        .collect();
    let (tx, mut rx) = mpsc::channel(WINDOW);
    let writer = RpcNotificationSender::new(tx);
    let mut bytes = vec![0xff; size];
    if let Some(last) = bytes.last_mut() {
        *last = 0;
    }
    let sending = stream.send_body(
        &writer,
        size as u64,
        bytes.as_slice(),
        |rest, mut block, last| async move {
            let (data, rest) = rest.split_at(block.as_ref().len());
            block.as_mut().copy_from_slice(data);
            assert_eq!(last, rest.is_empty());
            Ok((rest, block))
        },
    );
    let result = stream.run(sending).await.expect("send response");
    assert_eq!(result, Some(()));
    while let Ok(message) = rx.try_recv() {
        let RpcServerOutboundMessage::Binary(frame) = message else {
            anyhow::bail!("expected binary data");
        };
        incoming.send(JsonRpcConnectionEvent::Binary(frame)).await?;
    }
    incoming.send(success(id)).await?;
    let (length, body) = opening.await??;
    assert_eq!(length, size as u64);
    let chunks = body.try_collect::<Vec<_>>().await?;
    assert_eq!(chunks.iter().map(Bytes::len).collect::<Vec<_>>(), expected);
    assert_eq!(chunks.concat(), bytes);
    Ok(())
}

#[tokio::test]
async fn canceled_response_ignores_late_frames_and_reply() -> anyhow::Result<()> {
    let PendingResponse {
        rpc,
        id,
        opening,
        incoming,
        mut outgoing,
        ..
    } = pending_response().await?;
    opening.abort();
    assert!(matches!(opening.await, Err(e) if e.is_cancelled()));
    let Some(JSONRPCMessage::Notification(cancel)) = outgoing.recv().await else {
        anyhow::bail!("missing cancellation");
    };
    assert_eq!(cancel.method, STREAM_CONTROL_METHOD);
    assert_eq!(cancel.params, Some(serde_json::json!({"cancel": id})));

    // The first response and its completion may already be on the wire when
    // the client cancels. Neither may satisfy the replacement read.
    let next = tokio::spawn(request_bytes(rpc));
    let replacement = read_request_id(&mut outgoing).await?;
    assert_ne!(replacement, id);
    incoming.send(block(id, Some(2))).await?;
    incoming.send(block(id, /*size*/ None)).await?;
    incoming.send(success(id)).await?;
    incoming.send(block(replacement, Some(1))).await?;
    incoming.send(success(replacement)).await?;
    let (length, body) = next.await??;
    assert_eq!(length, 1);
    assert_eq!(
        body.try_collect::<Vec<_>>().await?,
        [Bytes::from_static(b"x")]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn paused_consumer_cannot_read_an_expired_first_block() -> anyhow::Result<()> {
    let PendingResponse {
        id,
        opening,
        incoming,
        ..
    } = pending_response().await?;
    incoming.send(block(id, Some(1))).await?;
    let (_, mut stream) = opening.await??;
    tokio::time::advance(Duration::from_secs(601)).await;
    let err = stream.try_next().await.expect_err("expired first block");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn ready_reply_cannot_use_the_rest_of_the_timer_tick() {
    tokio::time::advance(Duration::from_micros(500)).await;
    let deadline = tokio::time::Instant::now() - Duration::from_micros(100);
    let cancel = CancellationToken::new();
    let error = super::read_before(deadline, &cancel, std::future::ready(()))
        .await
        .expect_err("reply past its deadline");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test_case::test_case(1, false; "waiting for the terminal status")]
#[test_case::test_case(2, false; "waiting for the next block")]
#[test_case::test_case(1, true; "late success already queued")]
#[test_case::test_case(2, true; "late block already queued")]
#[tokio::test(start_paused = true)]
async fn stream_keeps_the_original_deadline(size: u64, late_reply: bool) -> anyhow::Result<()> {
    let PendingResponse {
        rpc,
        id,
        opening,
        incoming,
        ..
    } = pending_response().await?;
    tokio::time::advance(Duration::from_secs(599)).await;
    incoming.send(block(id, Some(size))).await?;
    let (_, mut stream) = opening.await??;
    assert_eq!(stream.try_next().await?, Some(Bytes::from_static(b"x")));
    if late_reply {
        // Resume the consumer only after the reader has queued the late reply.
        tokio::time::advance(Duration::from_secs(2)).await;
        if size > 1 {
            incoming.send(block(id, /*size*/ None)).await?;
        }
        incoming.send(success(id)).await?;
        let _drained = incoming.reserve_many(incoming.max_capacity()).await?;
    }
    let err = timeout(Duration::from_secs(2), stream.try_next())
        .await?
        .expect_err("read deadline expired");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(rpc.pending_request_count().await, 0);
    Ok(())
}

#[test_case::test_case(1; "disconnect after receiving every byte")]
#[test_case::test_case(2; "success status before promised length")]
#[tokio::test]
async fn incomplete_response(size: u64) -> anyhow::Result<()> {
    let PendingResponse {
        id,
        opening,
        incoming,
        ..
    } = pending_response().await?;
    incoming.send(block(id, Some(size))).await?;
    let (_, mut stream) = opening.await??;
    assert_eq!(
        stream.next().await.context("first block")??,
        Bytes::from_static(b"x")
    );
    if size > 1 {
        incoming.send(success(id)).await?;
    }
    drop(incoming);
    assert!(stream.next().await.context("missing failure")?.is_err());
    Ok(())
}

#[tokio::test]
async fn ordinary_result_after_the_first_frame_is_a_stream_failure() -> anyhow::Result<()> {
    let PendingResponse {
        id,
        opening,
        incoming,
        ..
    } = pending_response().await?;
    incoming.send(block(id, Some(1))).await?;
    let (_, mut stream) = opening.await??;
    incoming
        .send(JsonRpcConnectionEvent::message(JSONRPCMessage::Response(
            JSONRPCResponse {
                id: RequestId::Integer(id),
                result: serde_json::json!({"state": "other"}),
            },
        )))
        .await?;
    assert_eq!(
        stream.next().await.context("first block")??,
        Bytes::from_static(b"x")
    );
    assert!(stream.next().await.context("missing failure")?.is_err());
    Ok(())
}

#[test_case::test_case(2; "finish while the writer stays blocked")]
#[test_case::test_case(3; "return deferred credit when the writer recovers")]
#[tokio::test(start_paused = true)]
async fn saturated_stream_writer(size: u64) -> anyhow::Result<()> {
    let PendingResponse {
        id,
        opening,
        incoming,
        mut outgoing,
        writer,
        ..
    } = pending_response().await?;
    incoming.send(block(id, Some(size))).await?;
    let (_, mut stream) = opening.await??;
    assert_eq!(
        stream.next().await.context("missing data")??,
        Bytes::from_static(b"x")
    );
    let blocked = writer.reserve().await?;
    let next = stream.next();
    tokio::pin!(next);
    assert!(futures::poll!(&mut next).is_pending());
    incoming.try_send(block(id, /*size*/ None))?;
    let success = success(id);
    if size == 2 {
        incoming.try_send(success)?;
        assert_eq!(
            timeout(Duration::from_secs(1), next)
                .await?
                .context("lost tail")??,
            Bytes::from_static(b"x")
        );
        assert!(
            timeout(Duration::from_secs(1), stream.next())
                .await?
                .is_none()
        );
    } else {
        assert_eq!(
            timeout(Duration::from_secs(1), next)
                .await?
                .context("lost second block")??,
            Bytes::from_static(b"x")
        );
        drop(blocked);
        // The sender needs both credits before it can finish this test.
        let sender = async {
            for _ in 0..2 {
                let Some(JSONRPCMessage::Notification(ack)) = outgoing.recv().await else {
                    anyhow::bail!("missing credit");
                };
                assert_eq!(ack.params, Some(serde_json::json!({"consumed":id})));
            }
            incoming.try_send(block(id, /*size*/ None))?;
            incoming.try_send(success)?;
            anyhow::Ok(())
        };
        let (sent, last) = timeout(Duration::from_secs(1), async {
            tokio::join!(sender, stream.next())
        })
        .await?;
        sent?;
        assert_eq!(last.context("lost tail")??, Bytes::from_static(b"x"));
        assert!(stream.next().await.is_none());
    }
    Ok(())
}

// The transport can close after reading the reply but before the RPC task
// processes it. A failed credit notification must not overtake that reply.
#[test_case::test_case(true; "queued terminal response")]
#[test_case::test_case(false; "missing terminal response")]
#[tokio::test]
async fn disconnect_at_credit_boundary(complete: bool) -> anyhow::Result<()> {
    let PendingResponse {
        id,
        opening,
        incoming,
        disconnected,
        ..
    } = pending_response().await?;
    incoming.send(block(id, Some(2))).await?;
    let (_, mut stream) = opening.await??;
    assert_eq!(
        stream.next().await.context("missing data")??,
        Bytes::from_static(b"x")
    );
    // No await between filling the ordered queue, signalling EOF and
    // asking for the next block on the current-thread test runtime.
    incoming.try_send(block(id, /*size*/ None))?;
    if complete {
        incoming.try_send(success(id))?;
    }
    disconnected.send(true)?;
    drop(incoming);
    assert_eq!(
        stream.next().await.context("lost final block")??,
        Bytes::from_static(b"x")
    );
    let end = stream.next().await;
    if complete {
        assert!(end.is_none());
    } else {
        assert!(matches!(end, Some(Err(_))));
    }
    Ok(())
}

#[test_case::test_case(Some(1); "duplicate initial frame")]
#[test_case::test_case(None; "more bytes than declared")]
#[tokio::test]
async fn extra_frame_fails_before_exposing_its_bytes(length: Option<u64>) -> anyhow::Result<()> {
    let PendingResponse {
        id,
        opening,
        incoming,
        ..
    } = pending_response().await?;
    let size = if length.is_some() { 2 } else { 1 };
    incoming.send(block(id, Some(size))).await?;
    let (_, mut stream) = opening.await??;
    incoming.send(block(id, length)).await?;
    incoming.send(success(id)).await?;
    assert_eq!(stream.try_next().await?, Some(Bytes::from_static(b"x")));
    stream
        .try_next()
        .await
        .expect_err("unexpected second frame");
    Ok(())
}
