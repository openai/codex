//! Length-delimited binary responses on an authenticated RPC connection.
//! A numeric request ID routes each frame. The first frame declares the body
//! length and a final JSON-RPC reply commits the response.

use std::fmt;
use std::future::poll_fn;
use std::task::Poll;
use std::time::Duration;

use bytes::Buf;
use bytes::Bytes;
use codex_exec_server_protocol::JSONRPCErrorError;
use tokio::time::Instant;

use crate::ExecServerError;
use crate::rpc::internal_error;

mod receiver;
mod sender;

pub(crate) use receiver::BinaryResponse;
pub(crate) use sender::ResponseStream;
pub(crate) use sender::ResponseStreams;

pub(crate) const MAX_BLOCK_BYTES: usize = 512 * 1024;
// A single reader can keep 8 MiB in flight. Concurrent streams share the window.
pub(crate) const WINDOW: usize = 16;
pub(crate) const MAX_STREAMS: usize = 4;
pub(crate) const STREAM_TIMEOUT: Duration = Duration::from_secs(600);
const _: () = assert!(WINDOW >= MAX_STREAMS);

#[derive(PartialEq, Clone)]
pub(crate) struct BinaryFrame {
    pub(crate) id: i64,
    pub(crate) content_length: Option<u64>,
    pub(crate) data: Bytes,
}

impl fmt::Debug for BinaryFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinaryFrame")
            .field("len", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl BinaryFrame {
    // All integers are big-endian. The outside length also covers the tag.
    pub(crate) fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(21 + self.data.len());
        out.extend_from_slice(&[0; 4]);
        out.push(u8::from(self.content_length.is_none()));
        out.extend_from_slice(&self.id.to_be_bytes());
        if let Some(size) = self.content_length {
            out.extend_from_slice(&size.to_be_bytes());
        }
        out.extend_from_slice(&self.data);
        let len = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&len.to_be_bytes());
        out
    }

    pub(crate) fn decode(mut payload: Bytes) -> Result<Self, ExecServerError> {
        let invalid = || ExecServerError::Protocol("invalid binary response frame".to_owned());
        let first = match payload.first() {
            Some(0) if payload.len() >= 17 => true,
            Some(1) if payload.len() >= 9 => false,
            _ => return Err(invalid()),
        };
        payload.advance(1);
        let id = payload.get_i64();
        let content_length = first.then(|| payload.get_u64());
        if payload.len() > MAX_BLOCK_BYTES
            || payload.is_empty() && content_length != Some(0)
            || content_length.is_some_and(|length| length < payload.len() as u64)
        {
            return Err(invalid());
        }
        Ok(Self {
            id,
            content_length,
            // The decoder slices a shared reassembly buffer. Keep only this
            // block while a slow reader holds it, even after a large RPC reply.
            data: Bytes::copy_from_slice(&payload),
        })
    }
}

// Flow control is scoped to the request ID on this physical connection.
pub(crate) const STREAM_CONTROL_METHOD: &str = "rpc/streamControl";

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StreamControl {
    Consumed(i64),
    Cancel(i64),
}

// Tokio timeouts poll the inner future first, even after a stalled task
// resumes past its deadline. Check the clock before polling a producer and
// before accepting a result. The timer wakes a task with no other activity.
pub(crate) async fn finish_before<T>(
    deadline: Instant,
    operation: impl Future<Output = T>,
) -> Option<T> {
    let timer = tokio::time::sleep_until(deadline);
    tokio::pin!(operation, timer);
    poll_fn(|cx| {
        if Instant::now() >= deadline || timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        operation
            .as_mut()
            .poll(cx)
            .map(|value| (Instant::now() < deadline).then_some(value))
    })
    .await
}

// Bound each wait for capacity separately from the overall response deadline.
pub(crate) async fn wait_for_capacity<T>(
    wait: impl Future<Output = T>,
) -> Result<T, JSONRPCErrorError> {
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .map_err(|_| internal_error("response stream stalled".into()))
}
