use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::num::NonZeroUsize;
use std::num::ParseIntError;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use codex_exec_server_protocol::JSONRPCError;
use codex_exec_server_protocol::JSONRPCErrorError;
use codex_exec_server_protocol::JSONRPCNotification;
use codex_exec_server_protocol::JSONRPCRequest;
use codex_exec_server_protocol::JSONRPCResponse;
use codex_exec_server_protocol::ProcessId;
use codex_exec_server_protocol::RequestId;
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::Instrument;
use tracing::debug;
use tracing::warn;

use crate::protocol::ENVIRONMENT_INFO_METHOD;
use crate::protocol::ENVIRONMENT_STATUS_METHOD;
use crate::protocol::EXEC_SIGNAL_METHOD;
use crate::protocol::EXEC_TERMINATE_METHOD;
use crate::protocol::EXEC_WRITE_METHOD;
use crate::protocol::FS_CLOSE_METHOD;
use crate::protocol::FS_COPY_METHOD;
use crate::protocol::FS_CREATE_DIRECTORY_METHOD;
use crate::protocol::FS_OPEN_METHOD;
use crate::protocol::FS_READ_FILE_METHOD;
use crate::protocol::FS_REMOVE_METHOD;
use crate::protocol::FS_WRITE_BLOCK_METHOD;
use crate::protocol::FS_WRITE_FILE_METHOD;
use crate::protocol::FsOpenMode;
use crate::protocol::INITIALIZE_METHOD;
use crate::protocol::INITIALIZED_METHOD;
use crate::rpc::RpcCallError;
use crate::rpc::RpcRouter;
use crate::rpc::RpcServerOutboundMessage;
use crate::rpc::binary_response::MAX_STREAMS;
use crate::rpc::binary_response::STREAM_TIMEOUT;
use crate::rpc::binary_response::finish_before;
use crate::rpc::binary_response::wait_for_capacity;
use crate::rpc::internal_error;
use crate::rpc::invalid_request;
use crate::rpc::method_not_found;
use crate::rpc_server_requests::RpcServerRequestSender;
use crate::server::ExecServerHandler;
use crate::telemetry::ExecServerTelemetry;

pub(super) struct RequestDispatcher {
    router: Arc<RpcRouter<ExecServerHandler>>,
    handler: Arc<ExecServerHandler>,
    outgoing_tx: mpsc::Sender<RpcServerOutboundMessage>,
    disconnected_rx: watch::Receiver<bool>,
    requests: RpcServerRequestSender,
    telemetry: ExecServerTelemetry,
    lanes: Option<RequestLanes>,
    stream_tasks: Arc<Semaphore>,
    tasks: JoinSet<(RequestTaskResult, Option<WriteTarget>)>,
    initialized: bool,
}

impl RequestDispatcher {
    pub(super) fn new(
        router: Arc<RpcRouter<ExecServerHandler>>,
        handler: Arc<ExecServerHandler>,
        outgoing_tx: mpsc::Sender<RpcServerOutboundMessage>,
        disconnected_rx: watch::Receiver<bool>,
        requests: RpcServerRequestSender,
        telemetry: ExecServerTelemetry,
        mode: RequestDispatchMode,
    ) -> Self {
        let lanes = match mode {
            RequestDispatchMode::Inline => None,
            RequestDispatchMode::Concurrent {
                max_concurrent_requests,
            } => Some(RequestLanes {
                ordinary: Arc::new(Semaphore::new(max_concurrent_requests.get())),
                control: Arc::new(Semaphore::new(max_concurrent_requests.get())),
                last_write: HashMap::new(),
            }),
        };

        Self {
            router,
            handler,
            outgoing_tx,
            disconnected_rx,
            requests,
            telemetry,
            lanes,
            // Leave room for a rejection even when all active readers
            // need credit or cancellation from this dispatcher.
            stream_tasks: Arc::new(Semaphore::new(MAX_STREAMS + 1)),
            tasks: JoinSet::new(),
            initialized: false,
        }
    }

    // A concurrent read can close the connection while an inline operation
    // (even a protocol error) is waiting on the same full writer queue.
    pub(super) async fn run_until_closed<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        let mut disconnected = self.disconnected_rx.clone();
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                _ = disconnected.changed() => {
                    debug!("exec-server transport disconnected");
                    return None;
                }
                result = self.join_next(), if self.has_tasks() => {
                    if result == RequestTaskResult::ConnectionClosed {
                        return None;
                    }
                }
                result = &mut work => return Some(result),
            }
        }
    }

    fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }

    async fn join_next(&mut self) -> RequestTaskResult {
        match self.tasks.join_next().await {
            Some(Ok((result, target))) => {
                // A later write can already own this entry. Only remove a completed tail.
                if let Some(target) = target
                    && let Some(lanes) = &mut self.lanes
                    && let Entry::Occupied(entry) = lanes.last_write.entry(target)
                    && !entry.get().is_empty()
                {
                    entry.remove();
                }
                result
            }
            Some(Err(error)) => {
                warn!("exec-server request task failed: {error}");
                RequestTaskResult::ConnectionClosed
            }
            None => RequestTaskResult::Completed,
        }
    }

    pub(super) async fn handle_malformed_message(&mut self, reason: String) -> RequestTaskResult {
        warn!("ignoring malformed exec-server message: {reason}");
        if !self
            .send_error(RequestId::Integer(-1), invalid_request(reason))
            .await
        {
            return RequestTaskResult::ConnectionClosed;
        }

        RequestTaskResult::Completed
    }

    async fn send_error(&mut self, request_id: RequestId, error: JSONRPCErrorError) -> bool {
        let outgoing = self.outgoing_tx.clone();
        let message = RpcServerOutboundMessage::Error { request_id, error };
        matches!(
            self.run_until_closed(outgoing.send(message)).await,
            Some(Ok(()))
        )
    }

    pub(super) async fn handle_notification(
        &mut self,
        notification: JSONRPCNotification,
    ) -> RequestTaskResult {
        let is_initialized = notification.method == INITIALIZED_METHOD;
        let Some(route) = self.router.notification_route(notification.method.as_str()) else {
            warn!(
                "closing exec-server connection after unexpected notification: {}",
                notification.method
            );
            return RequestTaskResult::ConnectionClosed;
        };
        let notification = route(Arc::clone(&self.handler), notification);
        let Some(result) = self.run_until_closed(notification).await else {
            return RequestTaskResult::ConnectionClosed;
        };
        if let Err(error) = result {
            warn!("closing exec-server connection after protocol error: {error}");
            return RequestTaskResult::ConnectionClosed;
        }
        if is_initialized {
            self.initialized = true;
        }

        RequestTaskResult::Completed
    }

    pub(super) fn handle_response(&self, response: JSONRPCResponse) -> RequestTaskResult {
        if !self
            .requests
            .complete(response.id.clone(), Ok(response.result))
        {
            warn!(
                "closing exec-server connection after unexpected client response: {:?}",
                response.id
            );
            return RequestTaskResult::ConnectionClosed;
        }

        RequestTaskResult::Completed
    }

    pub(super) fn handle_error(&self, error: JSONRPCError) -> RequestTaskResult {
        if !self
            .requests
            .complete(error.id.clone(), Err(RpcCallError::Server(error.error)))
        {
            warn!(
                "closing exec-server connection after unexpected client error: {:?}",
                error.id
            );
            return RequestTaskResult::ConnectionClosed;
        }

        RequestTaskResult::Completed
    }

    pub(super) async fn dispatch_request(
        &mut self,
        request: JSONRPCRequest,
        request_span: tracing::Span,
        queued_at: Instant,
    ) -> RequestTaskResult {
        let started_at = Instant::now();
        let Some((method, route)) = self.router.request_route(request.method.as_str()) else {
            let method = "unknown";
            self.telemetry
                .request_queue_completed(method, queued_at.elapsed());
            request_span.record("otel.name", method);
            request_span.record(
                "rpc.dispatch_offset_ns",
                i64::try_from(queued_at.elapsed().as_nanos()).unwrap_or(i64::MAX),
            );
            let error = method_not_found(format!(
                "exec-server stub does not implement `{}` yet",
                request.method
            ));
            if !self.send_error(request.id, error).await {
                request_span.record("result", "disconnected");
                self.telemetry.request_completed(
                    method,
                    "disconnected",
                    started_at.elapsed(),
                    queued_at.elapsed(),
                );
                return RequestTaskResult::ConnectionClosed;
            }
            request_span.record(
                "rpc.response_enqueue_offset_ns",
                i64::try_from(queued_at.elapsed().as_nanos()).unwrap_or(i64::MAX),
            );
            request_span.record("result", "error");
            self.telemetry.request_completed(
                method,
                "error",
                started_at.elapsed(),
                queued_at.elapsed(),
            );
            return RequestTaskResult::Completed;
        };

        request_span.record("otel.name", method);
        let stdin = if method == EXEC_WRITE_METHOD && self.lanes.is_some() && self.initialized {
            request
                .params
                .as_ref()
                .and_then(|params| params.get("processId").or_else(|| params.get(0)))
                .and_then(|id| ProcessId::deserialize(id).ok())
        } else {
            None
        };
        // WireFsReadFileParams accepts named or positional arguments. Only an
        // explicit stream consumes a streaming slot. Buffered reads keep their lane.
        let binary_response = method == FS_READ_FILE_METHOD
            && request
                .params
                .as_ref()
                .and_then(|params| params.get("streamResponse").or_else(|| params.get(3)))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
        let stream = binary_response.then(|| {
            (
                request.id.clone(),
                tokio::time::Instant::now() + STREAM_TIMEOUT,
            )
        });
        let mutates_files = match method {
            // WireFsOpenParams accepts named or positional arguments and defaults to read.
            FS_OPEN_METHOD => {
                request
                    .params
                    .as_ref()
                    .and_then(|params| params.get("mode").or_else(|| params.get(2)))
                    .and_then(|mode| FsOpenMode::deserialize(mode).ok())
                    == Some(FsOpenMode::Replace)
            }
            FS_WRITE_FILE_METHOD
            | FS_WRITE_BLOCK_METHOD
            | FS_CREATE_DIRECTORY_METHOD
            | FS_REMOVE_METHOD
            | FS_COPY_METHOD => true,
            _ => false,
        };
        let route_setup_started_at = Instant::now();
        let route = route(Arc::clone(&self.handler), request);
        let route_setup_duration = route_setup_started_at.elapsed();
        let outgoing_tx = self.outgoing_tx.clone();
        let mut disconnected_rx = self.disconnected_rx.clone();
        let telemetry = self.telemetry.clone();
        let task = async move {
            request_span.record(
                "rpc.dispatch_offset_ns",
                i64::try_from(queued_at.elapsed().as_nanos()).unwrap_or(i64::MAX),
            );
            telemetry.request_queue_completed(
                method,
                queued_at.elapsed().saturating_sub(route_setup_duration),
            );
            // A request can wait for another stream to finish. Spend only
            // the remaining budget on the producer and its terminal reply.
            let produce = async {
                let Some((id, deadline)) = &stream else {
                    return route.await;
                };
                finish_before(*deadline, route).await.unwrap_or_else(|| {
                    Some(RpcServerOutboundMessage::Error {
                        request_id: id.clone(),
                        error: internal_error("response stream timed out".into()),
                    })
                })
            };
            let message = tokio::select! {
                message = produce.instrument(request_span.clone()) => message,
                _ = disconnected_rx.changed() => {
                    request_span.record("result", "disconnected");
                    telemetry.request_completed(
                        method,
                        "disconnected",
                        started_at.elapsed(),
                        queued_at.elapsed(),
                    );
                    return RequestTaskResult::ConnectionClosed;
                }
            };
            let result = request_result(method, &message);
            let response_sent = match message {
                Some(message) => {
                    let enqueue = async {
                        if let Some((_, deadline)) = stream {
                            enqueue_stream_reply(&outgoing_tx, message, deadline).await
                        } else {
                            outgoing_tx.send(message).await.is_ok()
                        }
                    };
                    let response_sent = tokio::select! {
                        sent = enqueue => sent,
                        _ = disconnected_rx.changed() => false,
                    };
                    if response_sent {
                        request_span.record(
                            "rpc.response_enqueue_offset_ns",
                            i64::try_from(queued_at.elapsed().as_nanos()).unwrap_or(i64::MAX),
                        );
                    }
                    response_sent
                }
                None => true,
            };
            if !response_sent {
                request_span.record("result", "disconnected");
                telemetry.request_completed(
                    method,
                    "disconnected",
                    started_at.elapsed(),
                    queued_at.elapsed(),
                );
                return RequestTaskResult::ConnectionClosed;
            }
            request_span.record("result", result);
            telemetry.request_completed(method, result, started_at.elapsed(), queued_at.elapsed());
            RequestTaskResult::Completed
        };

        let Some(lanes) = &mut self.lanes else {
            // Keep requests ordered when concurrent dispatch is not enabled.
            return task.await;
        };
        // Finish the handshake before concurrent requests can observe session state.
        if method == INITIALIZE_METHOD || !self.initialized {
            return self
                .run_until_closed(task)
                .await
                .unwrap_or(RequestTaskResult::ConnectionClosed);
        }

        if binary_response {
            // The reader limit excludes malformed requests, failed opens
            // and queued replies. Bound all tasks *before* spawning them so
            // a peer that stops reading also stops dispatch.
            let permit = Arc::clone(&self.stream_tasks).acquire_owned();
            let Some(Ok(permit)) = self.run_until_closed(permit).await else {
                return RequestTaskResult::ConnectionClosed;
            };
            self.tasks.spawn(async move {
                let _permit = permit;
                (task.await, None)
            });
            return RequestTaskResult::Completed;
        }

        // Reserve capacity for health checks and cleanup while ordinary requests are blocked.
        let admission = if matches!(
            method,
            ENVIRONMENT_INFO_METHOD
                | ENVIRONMENT_STATUS_METHOD
                | EXEC_SIGNAL_METHOD
                | EXEC_TERMINATE_METHOD
                | FS_CLOSE_METHOD
        ) {
            Arc::clone(&lanes.control)
        } else {
            Arc::clone(&lanes.ordinary)
        };

        // Link writes in arrival order. A blocked stdin must not stall other processes or files.
        // Wait before taking a permit so queued writes leave room for reads.
        let write_target = if mutates_files {
            Some(WriteTarget::FileSystem)
        } else {
            stdin.map(WriteTarget::Stdin)
        };
        let (previous, done) = if let Some(target) = &write_target {
            let (tx, rx) = oneshot::channel();
            (lanes.last_write.insert(target.clone(), rx), Some(tx))
        } else {
            (None, None)
        };

        // TODO(anp) bound queued request bytes without blocking later responses or cleanup.
        let run = async move {
            if let Some(previous) = previous
                && previous.await.is_err()
            {
                return RequestTaskResult::ConnectionClosed;
            }
            let Ok(_permit) = admission.acquire_owned().await else {
                return RequestTaskResult::ConnectionClosed;
            };
            let result = task.await;
            if result == RequestTaskResult::Completed
                && let Some(done) = done
            {
                let _ = done.send(());
            }
            result
        };
        self.tasks.spawn(async move { (run.await, write_target) });
        RequestTaskResult::Completed
    }

    pub(super) async fn shutdown(mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}

/// Per-connection request dispatch policy for local and remote exec-servers.
#[derive(Clone, Copy, Debug)]
pub enum RequestDispatchMode {
    Inline,
    Concurrent {
        max_concurrent_requests: ConcurrentRequestLimit,
    },
}

impl RequestDispatchMode {
    /// Default value of the exec-server CLI's `--concurrent-requests` option.
    pub const DEFAULT_CONCURRENT_REQUESTS: &'static str = "32";
}

/// A valid request concurrency limit accepted by Tokio's semaphore.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConcurrentRequestLimit(usize);

impl ConcurrentRequestLimit {
    /// Returns a limit when it enables concurrency and fits Tokio's semaphore.
    pub fn new(max_concurrent_requests: usize) -> Option<Self> {
        if !(2..=Semaphore::MAX_PERMITS).contains(&max_concurrent_requests) {
            return None;
        }

        Some(Self(max_concurrent_requests))
    }

    /// Returns the validated number of concurrent requests.
    pub fn get(self) -> usize {
        self.0
    }
}

impl FromStr for RequestDispatchMode {
    type Err = ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let max_concurrent_requests = value.parse::<NonZeroUsize>()?.get();
        if max_concurrent_requests == 1 {
            Ok(Self::Inline)
        } else {
            Ok(Self::Concurrent {
                max_concurrent_requests: ConcurrentRequestLimit(
                    max_concurrent_requests.min(Semaphore::MAX_PERMITS),
                ),
            })
        }
    }
}

struct RequestLanes {
    ordinary: Arc<Semaphore>,
    control: Arc<Semaphore>,
    last_write: HashMap<WriteTarget, oneshot::Receiver<()>>,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum WriteTarget {
    FileSystem,
    Stdin(ProcessId),
}

#[derive(Eq, PartialEq)]
pub(super) enum RequestTaskResult {
    Completed,
    ConnectionClosed,
}

// The dispatcher holds a stream permit through the terminal reply. Never
// enqueue a late success, even if the writer becomes ready on the same poll.
async fn enqueue_stream_reply(
    writer: &mpsc::Sender<RpcServerOutboundMessage>,
    message: RpcServerOutboundMessage,
    deadline: tokio::time::Instant,
) -> bool {
    let slot = tokio::select! {
        biased;
        // A producer that timed out may still report its error to a ready peer.
        slot = wait_for_capacity(writer.reserve()) => slot,
        () = tokio::time::sleep_until(deadline) => return false,
    };
    let Ok(Ok(slot)) = slot else {
        return false;
    };
    if tokio::time::Instant::now() >= deadline
        && matches!(message, RpcServerOutboundMessage::Response { .. })
    {
        return false;
    }
    slot.send(message);
    true
}

fn request_result(method: &str, message: &Option<RpcServerOutboundMessage>) -> &'static str {
    match message {
        None if method == FS_READ_FILE_METHOD => "canceled",
        Some(RpcServerOutboundMessage::Error { .. }) => "error",
        Some(
            RpcServerOutboundMessage::Request(_)
            | RpcServerOutboundMessage::Response { .. }
            | RpcServerOutboundMessage::Binary(_)
            | RpcServerOutboundMessage::Notification(_),
        )
        | None => "success",
    }
}

#[cfg(test)]
#[path = "request_dispatcher_tests.rs"]
mod tests;
