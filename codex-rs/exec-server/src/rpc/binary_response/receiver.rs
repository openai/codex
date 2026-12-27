//! Receive an ordered binary response and its terminal status on one RPC
//! connection. Only return credit as the caller consumes the response.

use std::future::ready;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCNotification;
use codex_exec_server_protocol::RequestId;
use futures::Stream;
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::BinaryFrame;
use super::MAX_STREAMS;
use super::STREAM_CONTROL_METHOD;
use super::STREAM_TIMEOUT;
use super::StreamControl;
use super::WINDOW;
use super::finish_before;
use crate::ExecServerError;
use crate::client_telemetry::record_client_request;
use crate::rpc::RpcCallError;
use crate::rpc::RpcClient;
use crate::rpc::RpcCompletion;

/// An RPC may return a regular result instead of starting a binary body.
pub(crate) enum BinaryResponse<T> {
    Data(T),
    Reply(serde_json::Value),
}

struct ResponseReceiver {
    method: &'static str,
    rpc: Arc<RpcClient>,
    _slot: OwnedSemaphorePermit,
    id: i64,
    chunks: mpsc::Receiver<BinaryFrame>,
    status: oneshot::Receiver<RpcCompletion>,
    remaining: u64,
    credits_due: usize,
}

// A paused consumer can resume with a reply already queued. Cancellation
// and the deadline must take precedence, even for the terminal reply.
async fn read_before<T>(
    deadline: Instant,
    cancel: &CancellationToken,
    read: impl Future<Output = T>,
) -> io::Result<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(io::ErrorKind::ConnectionAborted.into()),
        result = finish_before(deadline, read) => result.ok_or_else(|| io::ErrorKind::TimedOut.into()),
    }
}

impl RpcClient {
    /// The first frame supplies the byte length. The body succeeds only after
    /// exactly that many bytes and a successful terminal response.
    pub(crate) async fn call_binary(
        self: Arc<Self>,
        method: &'static str,
        params: impl Serialize,
        cancel: CancellationToken,
    ) -> Result<
        BinaryResponse<(u64, impl Stream<Item = io::Result<Bytes>> + Send + 'static)>,
        ExecServerError,
    > {
        record_client_request(self.metrics.as_ref(), method);
        // Bound requests even if a stalled peer never reads them. Keep the
        // permit while a slow consumer still owns buffered data.
        let slot = Arc::clone(&self.stream_slots)
            .try_acquire_owned()
            .map_err(|_| RpcCallError::PendingRequestLimitExceeded { limit: MAX_STREAMS })?;
        let id = self.next_request_id.fetch_add(1, Ordering::SeqCst);
        let request_id = RequestId::Integer(id);
        let (tx, chunks) = mpsc::channel(WINDOW);
        let status = self.register(&request_id, Some(tx))?;
        let mut receiver = ResponseReceiver {
            method,
            rpc: self,
            _slot: slot,
            id,
            chunks,
            status,
            remaining: 0,
            credits_due: 0,
        };
        // The peer can keep the connection alive without replying to this request.
        // Bound every wait, including enqueue and completion, by one deadline.
        let deadline = Instant::now() + STREAM_TIMEOUT;
        let first = read_before(deadline, &cancel, async {
            receiver
                .rpc
                .enqueue(
                    method,
                    request_id,
                    serde_json::to_value(params)?,
                    /*trace_fallback*/ None,
                )
                .await?;
            receiver.next_part().await
        })
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => ExecServerError::RpcTimedOut {
                method: method.to_owned(),
                timeout: STREAM_TIMEOUT,
            },
            _ => ExecServerError::Disconnected(error.to_string()),
        })??;
        let first = match first {
            BinaryResponse::Data(frame) => frame,
            BinaryResponse::Reply(reply) if !reply.is_null() => {
                return Ok(BinaryResponse::Reply(reply));
            }
            BinaryResponse::Reply(_) => {
                return Err(ExecServerError::Protocol(
                    "missing initial binary frame".into(),
                ));
            }
        };
        let content_length = first
            .content_length
            .ok_or_else(|| ExecServerError::Protocol("missing response length".into()))?;
        receiver.remaining = content_length;
        let stream = futures::stream::try_unfold(
            (
                receiver,
                (!first.data.is_empty()).then_some(first.data),
                cancel,
            ),
            move |(mut receiver, first, cancel)| async move {
                let data = if let Some(data) = first {
                    read_before(deadline, &cancel, ready(data)).await?
                } else {
                    let chunk = match read_before(deadline, &cancel, receiver.next_part())
                        .await?
                        .map_err(io::Error::other)?
                    {
                        BinaryResponse::Data(chunk) => chunk,
                        BinaryResponse::Reply(reply)
                            if reply.is_null() && receiver.remaining == 0 =>
                        {
                            return Ok(None);
                        }
                        BinaryResponse::Reply(_) => {
                            return Err(io::Error::other("incomplete binary response"));
                        }
                    };
                    if chunk.content_length.is_some() {
                        return Err(io::Error::other("duplicate initial binary frame"));
                    }
                    chunk.data
                };
                receiver.remaining = receiver
                    .remaining
                    .checked_sub(data.len() as u64)
                    .ok_or_else(|| io::Error::other("response exceeded declared length"))?;
                Ok(Some((data, (receiver, None, cancel))))
            },
        );
        Ok(BinaryResponse::Data((content_length, stream)))
    }
}

impl ResponseReceiver {
    async fn receive(&mut self) -> Option<BinaryFrame> {
        if self.remaining != 0 {
            self.credits_due += 1;
            let consumed = StreamControl::Consumed(self.id);
            // Prefer sending credit, but keep draining the ordered reader when
            // the writer is full. Return any deferred credit on the next poll.
            // A queued terminal reply makes further credit unnecessary.
            while self.credits_due != 0 && !self.chunks.is_closed() {
                tokio::select! {
                    biased;
                    result = self.rpc.notify(STREAM_CONTROL_METHOD, &consumed) => {
                        if result.is_err() {
                            break;
                        }
                        self.credits_due -= 1;
                    }
                    chunk = self.chunks.recv() => return chunk,
                }
            }
        }
        self.chunks.recv().await
    }

    async fn next_part(&mut self) -> Result<BinaryResponse<BinaryFrame>, ExecServerError> {
        if let Some(chunk) = self.receive().await {
            return Ok(BinaryResponse::Data(chunk));
        }
        let response = (&mut self.status).await.map_err(|_| RpcCallError::Closed)?;
        response.record_receipt(self.method);
        Ok(BinaryResponse::Reply(response.result?))
    }
}

impl Drop for ResponseReceiver {
    fn drop(&mut self) {
        if self
            .rpc
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&RequestId::Integer(self.id))
            .is_some()
            && let Ok(params) = serde_json::to_value(StreamControl::Cancel(self.id))
        {
            // If a saturated queue cannot accept cancellation the sender stops
            // after its outstanding credit and releases its resources on timeout.
            let _ = self
                .rpc
                .write_tx
                .try_send(JSONRPCMessage::Notification(JSONRPCNotification {
                    method: STREAM_CONTROL_METHOD.to_owned(),
                    params: Some(params),
                }));
        }
    }
}

#[cfg(test)]
#[path = "receiver_tests.rs"]
mod tests;
