#![cfg(test)]
//! Checks that HTTP body cleanup cannot delay or change the result of a Responses stream.

use super::spawn_response_stream;
use crate::common::ResponseEvent;
use bytes::Bytes;
use codex_client::StreamResponse;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::TRANSFER_ENCODING;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

async fn complete_before_final_chunk(
    buffered: &[u8],
    tail: &'static [&'static [u8]],
) -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
    let (finish, trailer) = oneshot::channel::<()>();
    let (at_end, ended) = oneshot::channel();
    let mut completed =
        Vec::from(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"done\"}}\n\n");
    completed.extend_from_slice(buffered);
    let chunks =
        std::iter::once(Bytes::from(completed)).chain(tail.iter().copied().map(Bytes::from_static));
    let end = stream::unfold((trailer, at_end), |(trailer, at_end)| async move {
        let _ = trailer.await;
        let _ = at_end.send(());
        None
    });
    let mut headers = HeaderMap::new();
    headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    let events: Vec<_> = spawn_response_stream(
        StreamResponse {
            status: StatusCode::OK,
            headers,
            bytes: Box::pin(stream::iter(chunks.map(Ok)).chain(end)),
        },
        Duration::from_secs(60),
        /*telemetry*/ None,
        /*turn_state*/ None,
    )
    .try_collect()
    .await
    .unwrap();

    assert!(
        matches!(events.last(), Some(ResponseEvent::Completed { response_id, .. }) if response_id == "done")
    );
    (finish, ended)
}

#[tokio::test(start_paused = true)]
async fn reads_a_late_final_chunk_after_closing_the_event_channel() {
    let (finish, ended) = complete_before_final_chunk(&[], &[b"data: [DO", b"NE]\r\n\r\n"]).await;
    finish.send(()).unwrap();
    ended.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_stalled_final_chunk_does_not_keep_the_body_open() {
    let (mut finish, _) = complete_before_final_chunk(&[], &[]).await;
    assert!(!finish.is_closed());
    timeout(Duration::from_secs(1), finish.closed())
        .await
        .expect("a stalled final chunk must release the response body");
}

#[tokio::test(start_paused = true)]
async fn only_chunks_read_after_parsing_count_toward_cleanup() {
    // The same 17 bytes can arrive in the parser's last read or in later reads.
    let (finish, ended) = complete_before_final_chunk(b"data: [DONE]\r\n\r\n!", &[]).await;
    finish.send(()).unwrap();
    ended.await.unwrap();

    let (finish, _) = complete_before_final_chunk(&[], &[b"data: [DONE]\r\n\r\n", b"!"]).await;
    assert!(finish.is_closed());
}
