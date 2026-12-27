//! Producer-side flow control. Bound both the unconsumed blocks per response
//! and the total number of blocks queued for the connection writer.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::Weak;

use bytes::Bytes;
use codex_exec_server_protocol::JSONRPCErrorError;
use codex_exec_server_protocol::RequestId;
use tokio::sync::Notify;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::BinaryFrame;
use super::MAX_BLOCK_BYTES;
use super::MAX_STREAMS;
use super::StreamControl;
use super::WINDOW;
use super::wait_for_capacity;
use crate::rpc::RpcNotificationSender;
use crate::rpc::internal_error;
use crate::rpc::invalid_params;
use crate::rpc::invalid_request;

// The receiver can forward only complete blocks. Start within one Noise
// record and a typical initial TCP window, then grow as the link fills.
const FIRST_BLOCK_BYTES: u64 = 8 * 1024;

type ActiveStreams = HashMap<i64, Weak<ResponseStream>>;

pub(crate) struct ResponseStreams {
    shutdown: CancellationToken,
    readers: Mutex<ActiveStreams>,
    reader_left: Notify,
    outbound: Arc<Semaphore>,
}

// A short response can finish before its first block reaches the writer.
// Charge the bytes to this connection until they leave both outbound queues,
// even if the reader already finished, canceled or received more credit.
pub(crate) struct QueuedBlock {
    data: Vec<u8>,
    _slot: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for QueuedBlock {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl AsMut<[u8]> for QueuedBlock {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

pub(crate) struct BlockCredit {
    slot: OwnedSemaphorePermit,
    outstanding: usize,
    window: usize,
}

pub(crate) struct ResponseStream {
    id: i64,
    outstanding: watch::Sender<usize>,
    cancel: CancellationToken,
    streams: Arc<ResponseStreams>,
}

impl Drop for ResponseStream {
    fn drop(&mut self) {
        // The active map uses weak references. Its next lookup will exclude us.
        self.streams.reader_left.notify_waiters();
    }
}

impl ResponseStreams {
    fn active(&self) -> MutexGuard<'_, ActiveStreams> {
        let mut active = self
            .readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.retain(|_, stream| stream.strong_count() != 0);
        active
    }

    pub(crate) fn new(shutdown: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            shutdown,
            readers: Mutex::default(),
            reader_left: Notify::new(),
            outbound: Arc::new(Semaphore::new(WINDOW)),
        })
    }

    pub(crate) fn reserve(
        self: &Arc<Self>,
        request_id: RequestId,
    ) -> Result<Arc<ResponseStream>, JSONRPCErrorError> {
        let mut active = self.active();
        let RequestId::Integer(id) = request_id else {
            return Err(invalid_params(
                "binary response requires a numeric request id".into(),
            ));
        };
        if active.len() >= MAX_STREAMS || active.contains_key(&id) {
            return Err(invalid_request("response stream unavailable".into()));
        }
        let stream = Arc::new(ResponseStream {
            id,
            outstanding: watch::Sender::new(0),
            streams: Arc::clone(self),
            cancel: self.shutdown.child_token(),
        });
        active.insert(id, Arc::downgrade(&stream));
        Ok(stream)
    }

    pub(crate) fn control(&self, control: StreamControl) {
        let mut active = self.active();
        match control {
            StreamControl::Cancel(id) => {
                // The next request can arrive before the canceled task runs again.
                if let Some(stream) = active.remove(&id).and_then(|d| d.upgrade()) {
                    stream.cancel.cancel();
                    self.reader_left.notify_waiters();
                }
            }
            StreamControl::Consumed(id) => {
                // Acknowledgments may cross the terminal reply.
                if let Some(stream) = active.get(&id).and_then(Weak::upgrade) {
                    stream.outstanding.send_modify(|n| *n = n.saturating_sub(1));
                }
            }
        }
    }
}

impl ResponseStream {
    /// Stop producing data on cancellation and finish successful streams
    /// with an ordinary RPC completion after the last binary frame.
    pub(crate) async fn run<T>(
        &self,
        send: impl Future<Output = Result<T, JSONRPCErrorError>>,
    ) -> Result<Option<T>, JSONRPCErrorError> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Ok(None),
            // The dispatcher owns one deadline from admission through reply.
            result = send => result.map(Some),
        }
    }

    /// Give the producer an exactly sized buffer only after acquiring credit.
    /// It can move both source and buffer into a worker without losing the
    /// queue permit on cancellation. The final fill also runs for empty bodies.
    pub(crate) async fn send_body<S, F>(
        &self,
        writer: &RpcNotificationSender,
        length: u64,
        mut source: S,
        fill: impl Fn(S, QueuedBlock, bool) -> F,
    ) -> Result<(), JSONRPCErrorError>
    where
        F: Future<Output = Result<(S, QueuedBlock), JSONRPCErrorError>>,
    {
        let mut remaining = length;
        loop {
            let credit = self.next_block().await?;
            // Double the prefix available to the reader up to a full block.
            // If the remaining blocks would fill its current share exactly,
            // another short block could cost an extra window.
            let max = MAX_BLOCK_BYTES as u64;
            let needed = remaining.div_ceil(max);
            let limit = if (credit.outstanding as u64 + needed).is_multiple_of(credit.window as u64)
            {
                max
            } else {
                (length - remaining).clamp(FIRST_BLOCK_BYTES, max)
            };
            let count = remaining.min(limit);
            let block = QueuedBlock {
                data: vec![0; count as usize],
                _slot: credit.slot,
            };
            let (next, block) = fill(source, block, count == remaining).await?;
            writer
                .binary_frame(BinaryFrame {
                    id: self.id,
                    content_length: (remaining == length).then_some(length),
                    data: Bytes::from_owner(block),
                })
                .await?;
            remaining -= count;
            if remaining == 0 {
                return Ok(());
            }
            source = next;
        }
    }

    pub(crate) async fn next_block(&self) -> Result<BlockCredit, JSONRPCErrorError> {
        let mut outstanding = self.outstanding.subscribe();
        wait_for_capacity(async {
            loop {
                // Acquire queue space first. A reader can join while the writer
                // is full, and a paused reader must not hold a slot.
                let slot = Arc::clone(&self.streams.outbound)
                    .acquire_owned()
                    .await
                    .map_err(|_| internal_error("response stream canceled".into()))?;
                // Set up the wakeup before counting readers. A departure can
                // increase this reader's share without an acknowledgment.
                let reader_left = self.streams.reader_left.notified();
                {
                    // A wakeup can belong to an older, larger window. Count
                    // readers and claim the block under the same lock as joins.
                    let active = self.streams.active();
                    let window = WINDOW / active.len().max(1);
                    let used = *outstanding.borrow_and_update();
                    if used < window {
                        self.outstanding.send_modify(|n| *n += 1);
                        return Ok(BlockCredit {
                            slot,
                            outstanding: used,
                            window,
                        });
                    }
                }
                drop(slot);
                tokio::select! {
                    _ = reader_left => {}
                    result = outstanding.changed() => {
                        result.map_err(|_| internal_error("response stream canceled".into()))?;
                    }
                }
            }
        })
        .await?
    }
}

#[cfg(test)]
#[path = "sender_tests.rs"]
mod tests;
