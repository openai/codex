use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_exec_server_protocol::JSONRPCError;
use codex_exec_server_protocol::JSONRPCErrorError;
use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCNotification;
use codex_exec_server_protocol::JSONRPCRequest;
use codex_exec_server_protocol::JSONRPCResponse;
use codex_exec_server_protocol::RequestId;
use codex_otel::MetricsClient;
use codex_protocol::protocol::W3cTraceContext;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio::time::timeout;

use crate::client_telemetry::record_client_request;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcTransport;
use crate::rpc::binary_response::BinaryFrame;
use crate::rpc::binary_response::MAX_STREAMS;
use crate::rpc::binary_response::wait_for_capacity;
use crate::rpc_server_requests::RpcServerRequestSender;
use crate::rpc_timing::RpcCompletion;

#[cfg(test)]
#[path = "rpc_client_metrics_tests.rs"]
mod client_metrics_tests;

pub(crate) const SESSION_ALREADY_ATTACHED_ERROR_CODE: i64 = -32010;
const MAX_IN_FLIGHT_REGULAR_CALLS: usize = 1024;
const RESERVED_CLEANUP_CALLS: usize = 1;
const RESERVED_OUTBOUND_CONTROL_MESSAGES: usize = 16;

#[derive(Debug)]
pub(crate) enum RpcCallError {
    /// The underlying JSON-RPC transport closed before this call completed.
    Closed,
    /// The response bytes were valid JSON-RPC but not the expected result type.
    Json(serde_json::Error),
    /// The executor returned a JSON-RPC error response for this call.
    Server(JSONRPCErrorError),
    /// The executor did not return a response before the caller's deadline.
    TimedOut { method: String, timeout: Duration },
    /// The client has no more admission slots for this kind of request.
    PendingRequestLimitExceeded { limit: usize },
}

#[path = "rpc_pending_request.rs"]
mod pending_request;
use pending_request::PendingRequestGuard;

pub(crate) mod binary_response;

struct PendingRequest {
    response: oneshot::Sender<RpcCompletion>,
    frames: Option<mpsc::Sender<BinaryFrame>>,
}
type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
type RequestRoute<S> = Box<
    dyn Fn(Arc<S>, JSONRPCRequest) -> BoxFuture<Option<RpcServerOutboundMessage>> + Send + Sync,
>;
type NotificationRoute<S> =
    Box<dyn Fn(Arc<S>, JSONRPCNotification) -> BoxFuture<Result<(), String>> + Send + Sync>;

pub(crate) enum RpcCallTimeout {
    None,
    After(Duration),
}

#[derive(Debug)]
pub(crate) enum RpcClientEvent {
    Request {
        request: JSONRPCRequest,
        request_span: tracing::Span,
    },
    Notification(JSONRPCNotification),
    Disconnected {
        reason: Option<String>,
    },
}

pub(crate) enum RpcInboundRequestAdmissionError {
    InvalidRequestId,
    DuplicateRequestId,
    AtCapacity,
}

pub(crate) struct RpcInboundRequestGuard {
    request_id: RequestId,
    request_ids: Arc<StdMutex<HashSet<RequestId>>>,
    _call_slot: OwnedSemaphorePermit,
}

impl Drop for RpcInboundRequestGuard {
    fn drop(&mut self) {
        self.request_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.request_id);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RpcServerOutboundMessage {
    Binary(BinaryFrame),
    Request(JSONRPCRequest),
    Response {
        request_id: RequestId,
        result: Value,
    },
    Error {
        request_id: RequestId,
        error: JSONRPCErrorError,
    },
    Notification(JSONRPCNotification),
}

#[derive(Clone)]
pub(crate) struct RpcNotificationSender {
    outgoing_tx: mpsc::Sender<RpcServerOutboundMessage>,
    requests: RpcServerRequestSender,
}

impl RpcNotificationSender {
    pub(crate) fn new(outgoing_tx: mpsc::Sender<RpcServerOutboundMessage>) -> Self {
        let requests = RpcServerRequestSender::new(outgoing_tx.clone());
        Self {
            outgoing_tx,
            requests,
        }
    }

    pub(crate) fn request_sender(&self) -> RpcServerRequestSender {
        self.requests.clone()
    }

    async fn binary_frame(&self, frame: BinaryFrame) -> Result<(), JSONRPCErrorError> {
        wait_for_capacity(
            self.outgoing_tx
                .send(RpcServerOutboundMessage::Binary(frame)),
        )
        .await?
        .map_err(|_| internal_error("RPC connection closed".into()))
    }

    pub(crate) async fn response(
        &self,
        request_id: RequestId,
        result: Value,
    ) -> Result<(), JSONRPCErrorError> {
        self.outgoing_tx
            .send(RpcServerOutboundMessage::Response { request_id, result })
            .await
            .map_err(|_| internal_error("RPC connection closed while sending response".into()))
    }

    pub(crate) async fn notify<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<(), JSONRPCErrorError> {
        let params = serde_json::to_value(params).map_err(|err| internal_error(err.to_string()))?;
        self.outgoing_tx
            .send(RpcServerOutboundMessage::Notification(
                JSONRPCNotification {
                    method: method.to_string(),
                    params: Some(params),
                },
            ))
            .await
            .map_err(|_| internal_error("RPC connection closed while sending notification".into()))
    }

    pub(crate) fn try_notify<P: Serialize>(&self, method: &str, params: &P) -> bool {
        let Ok(permit) = self.outgoing_tx.try_reserve() else {
            return false;
        };
        if self.outgoing_tx.capacity() < RESERVED_OUTBOUND_CONTROL_MESSAGES {
            return false;
        }
        let Ok(params) = serde_json::to_value(params) else {
            return false;
        };
        permit.send(RpcServerOutboundMessage::Notification(
            JSONRPCNotification {
                method: method.to_string(),
                params: Some(params),
            },
        ));
        true
    }
}

pub(crate) struct RpcRouter<S> {
    request_routes: HashMap<&'static str, RequestRoute<S>>,
    notification_routes: HashMap<&'static str, NotificationRoute<S>>,
}

impl<S> Default for RpcRouter<S> {
    fn default() -> Self {
        Self {
            request_routes: HashMap::new(),
            notification_routes: HashMap::new(),
        }
    }
}

impl<S> RpcRouter<S>
where
    S: Send + Sync + 'static,
{
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn request<P, R, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + Send + 'static,
        F: Fn(Arc<S>, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, JSONRPCErrorError>> + Send + 'static,
    {
        self.request_with_trace(method, move |state, params, _trace| handler(state, params));
    }

    /// Supplies the incoming W3C carrier to handlers that need it without requiring a trace exporter.
    pub(crate) fn request_with_trace<P, R, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + Send + 'static,
        F: Fn(Arc<S>, P, Option<W3cTraceContext>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, JSONRPCErrorError>> + Send + 'static,
    {
        self.request_routes.insert(
            method,
            Box::new(move |state, request| {
                let trace = request.trace;
                let request_id = request.id;
                let params = request.params;
                let response =
                    decode_request_params::<P>(params).map(|params| handler(state, params, trace));
                Box::pin(async move {
                    let response = match response {
                        Ok(response) => response.await,
                        Err(error) => {
                            return Some(RpcServerOutboundMessage::Error { request_id, error });
                        }
                    };
                    Some(match response {
                        Ok(result) => match serde_json::to_value(result) {
                            Ok(result) => RpcServerOutboundMessage::Response { request_id, result },
                            Err(err) => RpcServerOutboundMessage::Error {
                                request_id,
                                error: internal_error(err.to_string()),
                            },
                        },
                        Err(error) => RpcServerOutboundMessage::Error { request_id, error },
                    })
                })
            }),
        );
    }

    /// Return a result for normal delivery, or `None` when the handler sends its own reply.
    pub(crate) fn request_with_id<P, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        F: Fn(Arc<S>, RequestId, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<Value>, JSONRPCErrorError>> + Send + 'static,
    {
        self.request_routes.insert(
            method,
            Box::new(move |state, request| {
                let request_id = request.id;
                let params = decode_request_params::<P>(request.params)
                    .map(|params| handler(state, request_id.clone(), params));
                Box::pin(async move {
                    let response = match params {
                        Ok(response) => response.await,
                        Err(error) => {
                            return Some(RpcServerOutboundMessage::Error { request_id, error });
                        }
                    };
                    match response {
                        Ok(result) => result.map(|result| RpcServerOutboundMessage::Response {
                            request_id,
                            result,
                        }),
                        Err(error) => Some(RpcServerOutboundMessage::Error { request_id, error }),
                    }
                })
            }),
        );
    }

    pub(crate) fn notification<P, F, Fut>(&mut self, method: &'static str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        F: Fn(Arc<S>, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.notification_routes.insert(
            method,
            Box::new(move |state, notification| {
                // The dispatcher logs this error. Serde may include the supplied
                // value, so identify the route by its registered name only.
                let params = decode_params::<P>(notification.params)
                    .map_err(|_| format!("invalid parameters for {method}"))
                    .map(|params| handler(state, params));
                Box::pin(async move {
                    let handler = match params {
                        Ok(handler) => handler,
                        Err(err) => return Err(err),
                    };
                    handler.await
                })
            }),
        );
    }

    pub(crate) fn request_route(&self, method: &str) -> Option<(&'static str, &RequestRoute<S>)> {
        self.request_routes
            .get_key_value(method)
            .map(|(&method, route)| (method, route))
    }

    pub(crate) fn notification_route(&self, method: &str) -> Option<&NotificationRoute<S>> {
        self.notification_routes.get(method)
    }
}

#[derive(Default)]
struct MissingWatch {
    id: u64,
    invalidated: Option<oneshot::Sender<()>>,
}

pub(crate) struct RpcClient {
    // EnvironmentInfo is cached for the lifetime of the session, but only
    // the peer on this particular connection may opt in to binary frames.
    pub(crate) checked_binary_file_read: AtomicBool,
    missing_watch: Arc<StdMutex<MissingWatch>>,
    metrics: Option<MetricsClient>,
    write_tx: mpsc::Sender<JSONRPCMessage>,
    pending: Arc<StdMutex<HashMap<RequestId, PendingRequest>>>,
    inbound_request_ids: Arc<StdMutex<HashSet<RequestId>>>,
    // Shared transport state from `JsonRpcConnection`. Calls use this to fail
    // immediately when the socket closes, even if no JSON-RPC error response
    // can be delivered for their request id.
    disconnected_rx: watch::Receiver<bool>,
    closed: Arc<AtomicBool>,
    shared_call_slots: Semaphore,
    stream_slots: Arc<Semaphore>,
    cleanup_call_slots: Semaphore,
    next_request_id: AtomicI64,
    transport_tasks: Vec<JoinHandle<()>>,
    transport: JsonRpcTransport,
    reader_task: JoinHandle<()>,
}

impl RpcClient {
    pub(crate) fn new(connection: JsonRpcConnection) -> (Self, mpsc::Receiver<RpcClientEvent>) {
        let JsonRpcConnection {
            outgoing_tx: write_tx,
            mut incoming_rx,
            disconnected_rx,
            task_handles: transport_tasks,
            transport,
        } = connection;
        let pending = Arc::new(StdMutex::new(HashMap::<RequestId, PendingRequest>::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = mpsc::channel(128);

        let missing_watch = Arc::new(StdMutex::new(MissingWatch::default()));
        let reader_watch = Arc::clone(&missing_watch);
        let pending_for_reader = Arc::clone(&pending);
        let closed_for_reader = Arc::clone(&closed);
        let transport_for_reader = transport.clone();
        let reader_task = tokio::spawn(async move {
            let disconnect_reason = loop {
                let Some(event) = incoming_rx.recv().await else {
                    break None;
                };
                match event {
                    JsonRpcConnectionEvent::Binary(frame) => {
                        let id = RequestId::Integer(frame.id);
                        let mut calls = pending_for_reader
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // Late frames after cancellation can be discarded. Never block the
                        // connection reader on an abandoned or over-window stream.
                        if let Some(tx) = calls.get(&id).and_then(|call| call.frames.as_ref())
                            && tx.try_send(frame).is_err()
                        {
                            calls.remove(&id);
                        }
                    }
                    JsonRpcConnectionEvent::Message(JSONRPCMessage::Notification(notification))
                        if notification.method == crate::protocol::FS_MISSING_CHANGED_METHOD =>
                    {
                        let changed = serde_json::from_value::<
                            crate::protocol::FsMissingChangedNotification,
                        >(
                            notification.params.unwrap_or(Value::Null)
                        );
                        let mut watch = reader_watch
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if changed
                            .as_ref()
                            .map_or(true, |changed| changed.watch_id == watch.id)
                            && let Some(invalidated) = watch.invalidated.take()
                        {
                            let _ = invalidated.send(());
                        }
                    }
                    JsonRpcConnectionEvent::Message(message) => {
                        if let Err(err) =
                            handle_server_message(&pending_for_reader, &event_tx, message).await
                        {
                            let _ = err;
                            break None;
                        }
                    }
                    JsonRpcConnectionEvent::QueuedRequest {
                        request,
                        request_span,
                        ..
                    } => {
                        if event_tx
                            .send(RpcClientEvent::Request {
                                request,
                                request_span,
                            })
                            .await
                            .is_err()
                        {
                            break None;
                        }
                    }
                    JsonRpcConnectionEvent::MalformedMessage { reason } => {
                        let _ = reason;
                        break None;
                    }
                    JsonRpcConnectionEvent::Disconnected { reason } => {
                        break reason;
                    }
                }
            };

            reader_watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .invalidated
                .take();
            closed_for_reader.store(true, Ordering::Release);
            drain_pending(&pending_for_reader);
            let _ = event_tx
                .send(RpcClientEvent::Disconnected {
                    reason: disconnect_reason,
                })
                .await;
            transport_for_reader.terminate();
        });

        (
            Self {
                checked_binary_file_read: AtomicBool::new(false),
                metrics: codex_otel::global(),
                missing_watch,
                write_tx,
                pending,
                inbound_request_ids: Arc::new(StdMutex::new(HashSet::new())),
                disconnected_rx,
                closed,
                shared_call_slots: Semaphore::new(MAX_IN_FLIGHT_REGULAR_CALLS),
                stream_slots: Arc::new(Semaphore::new(MAX_STREAMS)),
                cleanup_call_slots: Semaphore::new(RESERVED_CLEANUP_CALLS),
                next_request_id: AtomicI64::new(1),
                transport_tasks,
                transport,
                reader_task,
            },
            event_rx,
        )
    }

    pub(crate) fn admit_inbound_request(
        &self,
        request_id: &RequestId,
        call_slots: &Arc<Semaphore>,
    ) -> Result<RpcInboundRequestGuard, RpcInboundRequestAdmissionError> {
        let request_id = match request_id {
            RequestId::Integer(request_id) if *request_id >= 0 => request_id,
            RequestId::Integer(_) | RequestId::String(_) => {
                return Err(RpcInboundRequestAdmissionError::InvalidRequestId);
            }
        };
        let request_id = RequestId::Integer(*request_id);
        {
            let mut request_ids = self
                .inbound_request_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !request_ids.insert(request_id.clone()) {
                return Err(RpcInboundRequestAdmissionError::DuplicateRequestId);
            }
        }
        let call_slot = match Arc::clone(call_slots).try_acquire_owned() {
            Ok(call_slot) => call_slot,
            Err(_) => {
                self.inbound_request_ids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&request_id);
                return Err(RpcInboundRequestAdmissionError::AtCapacity);
            }
        };
        Ok(RpcInboundRequestGuard {
            request_id,
            request_ids: Arc::clone(&self.inbound_request_ids),
            _call_slot: call_slot,
        })
    }

    pub(crate) async fn notify<P: Serialize>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<(), RpcCallError> {
        let params = serde_json::to_value(params).map_err(RpcCallError::Json)?;
        if self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow() {
            return Err(RpcCallError::Closed);
        }
        self.write_tx
            .send(JSONRPCMessage::Notification(JSONRPCNotification {
                method: method.to_string(),
                params: Some(params),
            }))
            .await
            .map_err(|_| RpcCallError::Closed)
    }

    pub(crate) async fn respond<T: Serialize>(
        &self,
        request_id: RequestId,
        result: &T,
    ) -> Result<(), RpcCallError> {
        let result = serde_json::to_value(result).map_err(RpcCallError::Json)?;
        if self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow() {
            return Err(RpcCallError::Closed);
        }
        self.write_tx
            .send(JSONRPCMessage::Response(JSONRPCResponse {
                id: request_id,
                result,
            }))
            .await
            .map_err(|_| RpcCallError::Closed)
    }

    pub(crate) async fn respond_error(
        &self,
        request_id: RequestId,
        error: JSONRPCErrorError,
    ) -> Result<(), RpcCallError> {
        if self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow() {
            return Err(RpcCallError::Closed);
        }
        self.write_tx
            .send(JSONRPCMessage::Error(JSONRPCError {
                id: request_id,
                error,
            }))
            .await
            .map_err(|_| RpcCallError::Closed)
    }

    pub(crate) async fn watch_missing(
        &self,
        missing: Vec<codex_utils_path_uri::PathUri>,
        present: Option<codex_utils_path_uri::PathUri>,
    ) -> Result<Option<oneshot::Receiver<()>>, RpcCallError> {
        let (tx, rx) = oneshot::channel();
        let watch_id = {
            let mut watch = self
                .missing_watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watch.id += 1;
            watch.invalidated = Some(tx);
            watch.id
        };
        let response: crate::protocol::FsWatchMissingResponse = self
            .call(
                crate::protocol::FS_WATCH_MISSING_METHOD,
                &crate::protocol::FsWatchMissingParams {
                    watch_id,
                    missing,
                    present,
                },
            )
            .await?;
        Ok(response.watching.then_some(rx))
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow()
    }

    pub(crate) async fn close_transport(&self) {
        self.closed.store(true, Ordering::Release);
        self.missing_watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidated
            .take();
        self.transport.terminate();
        for task in &self.transport_tasks {
            task.abort();
        }
        drain_pending(&self.pending);
    }

    // Callers keep this permit until `call_inner` returns, so an executor
    // cannot free admission early by guessing a request id and replying before
    // the request leaves the outbound queue.
    fn acquire_regular_call_slot(&self) -> Result<SemaphorePermit<'_>, RpcCallError> {
        self.shared_call_slots.try_acquire().map_err(|_| {
            RpcCallError::PendingRequestLimitExceeded {
                limit: MAX_IN_FLIGHT_REGULAR_CALLS,
            }
        })
    }

    pub(crate) async fn call<P, T>(&self, method: &str, params: &P) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        self.call_with_trace_fallback(method, params, /*trace_fallback*/ None)
            .await
    }

    /// Uses the supplied carrier only when this process cannot create an active W3C span.
    #[tracing::instrument(
        name = "codex.exec_server.request",
        level = "info",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = method,
            method,
        )
    )]
    pub(crate) async fn call_with_trace_fallback<P, T>(
        &self,
        method: &str,
        params: &P,
        trace_fallback: Option<W3cTraceContext>,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        record_client_request(self.metrics.as_ref(), method);
        let _call_slot = self.acquire_regular_call_slot()?;
        self.call_inner(method, params, RpcCallTimeout::None, trace_fallback)
            .await
    }

    /// Send one request without creating the standard request span.
    ///
    /// Callers use this only when they install a more precise request span
    /// around the same wire operation.
    pub(crate) async fn call_untraced<P, T>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        record_client_request(self.metrics.as_ref(), method);
        let _call_slot = self.acquire_regular_call_slot()?;
        self.call_inner(
            method,
            params,
            RpcCallTimeout::None,
            /*trace_fallback*/ None,
        )
        .await
    }

    pub(crate) async fn call_with_timeout<P, T>(
        &self,
        method: &str,
        params: &P,
        call_timeout: Duration,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        record_client_request(self.metrics.as_ref(), method);
        let _call_slot = self.acquire_regular_call_slot()?;
        self.call_inner(
            method,
            params,
            RpcCallTimeout::After(call_timeout),
            /*trace_fallback*/ None,
        )
        .await
    }

    #[tracing::instrument(
        name = "codex.exec_server.request",
        level = "info",
        skip_all,
        fields(
            otel.kind = "client",
            otel.name = method,
            method,
        )
    )]
    pub(crate) async fn call_for_cleanup<P, T>(
        &self,
        method: &str,
        params: &P,
        call_timeout: RpcCallTimeout,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        record_client_request(self.metrics.as_ref(), method);
        let _call_slot = match self.shared_call_slots.try_acquire() {
            Ok(call_slot) => call_slot,
            Err(_) => match self.cleanup_call_slots.try_acquire() {
                Ok(call_slot) => call_slot,
                Err(_) => {
                    self.close_transport().await;
                    return Err(RpcCallError::Closed);
                }
            },
        };
        self.call_inner(method, params, call_timeout, /*trace_fallback*/ None)
            .await
    }

    fn register(
        &self,
        request_id: &RequestId,
        frames: Option<mpsc::Sender<BinaryFrame>>,
    ) -> Result<oneshot::Receiver<RpcCompletion>, RpcCallError> {
        let (response_tx, response_rx) = oneshot::channel();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Registering the pending request and checking disconnect must be
            // atomic with the reader's drain_pending path. Otherwise a call
            // can sneak in after the drain and wait forever.
            if self.closed.load(Ordering::Acquire) || *self.disconnected_rx.borrow() {
                return Err(RpcCallError::Closed);
            }
            pending.insert(
                request_id.clone(),
                PendingRequest {
                    response: response_tx,
                    frames,
                },
            );
        }

        Ok(response_rx)
    }

    async fn call_inner<P, T>(
        &self,
        method: &str,
        params: &P,
        call_timeout: RpcCallTimeout,
        trace_fallback: Option<W3cTraceContext>,
    ) -> Result<T, RpcCallError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        let request_id = RequestId::Integer(self.next_request_id.fetch_add(1, Ordering::SeqCst));
        let response_rx = self.register(&request_id, /*frames*/ None)?;
        let _pending = PendingRequestGuard {
            pending: &self.pending,
            request_id: request_id.clone(),
        };
        let params = serde_json::to_value(params).map_err(RpcCallError::Json)?;
        let response = self
            .send_request_and_wait(
                method,
                request_id,
                params,
                response_rx,
                call_timeout,
                trace_fallback,
            )
            .await?;
        serde_json::from_value(response).map_err(RpcCallError::Json)
    }

    async fn enqueue(
        &self,
        method: &str,
        request_id: RequestId,
        params: Value,
        trace_fallback: Option<W3cTraceContext>,
    ) -> Result<(), RpcCallError> {
        let enqueue_started = Instant::now();
        if self
            .write_tx
            .send(JSONRPCMessage::Request(JSONRPCRequest {
                id: request_id.clone(),
                method: method.to_string(),
                params: Some(params),
                trace: codex_otel::current_span_w3c_trace_context().or(trace_fallback),
            }))
            .await
            .is_err()
        {
            return Err(RpcCallError::Closed);
        }
        tracing::event!(
            name: "codex.exec_server.request_enqueued",
            target: "codex_otel.trace_safe",
            tracing::Level::INFO,
            event.name = "codex.exec_server.request_enqueued",
            rpc.method = method,
            enqueue_wait_ms = enqueue_started.elapsed().as_millis() as u64,
            outgoing_queue_depth = self.write_tx.max_capacity() - self.write_tx.capacity(),
            outgoing_queue_capacity = self.write_tx.max_capacity(),
        );
        Ok(())
    }

    // Sending and waiting are independent of P and T, so share this future
    // across typed calls. Register and serialize in call_inner in that order:
    // a disconnected client must still take precedence over a serialization error.
    async fn send_request_and_wait(
        &self,
        method: &str,
        request_id: RequestId,
        params: Value,
        response_rx: oneshot::Receiver<RpcCompletion>,
        call_timeout: RpcCallTimeout,
        trace_fallback: Option<W3cTraceContext>,
    ) -> Result<Value, RpcCallError> {
        self.enqueue(method, request_id, params, trace_fallback)
            .await?;
        // Do not race in-flight requests directly against the transport-close
        // watch value. The connection reader receives JSON-RPC messages and
        // the terminal disconnect event on one ordered queue, then drains any
        // still-pending requests. Awaiting this receiver preserves that order:
        // responses already read before EOF still win, and truly pending calls
        // are failed once the reader observes the disconnect.
        let response = match call_timeout {
            RpcCallTimeout::None => response_rx.await,
            RpcCallTimeout::After(call_timeout) => match timeout(call_timeout, response_rx).await {
                Ok(response) => response,
                Err(_) => {
                    return Err(RpcCallError::TimedOut {
                        method: method.to_string(),
                        timeout: call_timeout,
                    });
                }
            },
        };
        let completion = response.map_err(|_| RpcCallError::Closed)?;
        completion.record_receipt(method);
        completion.result
    }

    #[cfg(test)]
    pub(crate) async fn pending_request_count(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.missing_watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidated
            .take();
        self.transport.terminate();
        for task in &self.transport_tasks {
            task.abort();
        }
        self.reader_task.abort();
    }
}

pub(crate) fn encode_server_message(
    message: RpcServerOutboundMessage,
) -> Result<JSONRPCMessage, serde_json::Error> {
    match message {
        RpcServerOutboundMessage::Binary(_) => Err(serde::ser::Error::custom(
            "binary response requires Noise transport",
        )),
        RpcServerOutboundMessage::Request(request) => Ok(JSONRPCMessage::Request(request)),
        RpcServerOutboundMessage::Response { request_id, result } => {
            Ok(JSONRPCMessage::Response(JSONRPCResponse {
                id: request_id,
                result,
            }))
        }
        RpcServerOutboundMessage::Error { request_id, error } => {
            Ok(JSONRPCMessage::Error(JSONRPCError {
                id: request_id,
                error,
            }))
        }
        RpcServerOutboundMessage::Notification(notification) => {
            Ok(JSONRPCMessage::Notification(notification))
        }
    }
}

pub(crate) fn invalid_request(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32600,
        data: None,
        message,
    }
}

pub(crate) fn session_already_attached(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: SESSION_ALREADY_ATTACHED_ERROR_CODE,
        data: None,
        message,
    }
}

pub(crate) fn method_not_found(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32601,
        data: None,
        message,
    }
}

pub(crate) fn invalid_params(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32602,
        data: None,
        message,
    }
}

pub(crate) fn not_found(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32004,
        data: None,
        message,
    }
}

pub(crate) fn internal_error(message: String) -> JSONRPCErrorError {
    JSONRPCErrorError {
        code: -32603,
        data: None,
        message,
    }
}

fn decode_request_params<P>(params: Option<Value>) -> Result<P, JSONRPCErrorError>
where
    P: DeserializeOwned,
{
    decode_params(params).map_err(|err| invalid_params(err.to_string()))
}

fn decode_params<P>(params: Option<Value>) -> Result<P, serde_json::Error>
where
    P: DeserializeOwned,
{
    let params = params.unwrap_or(Value::Null);
    let retry_as_null = matches!(&params, Value::Object(map) if map.is_empty());
    match serde_json::from_value(params) {
        Ok(params) => Ok(params),
        Err(err) => {
            if retry_as_null {
                serde_json::from_value(Value::Null).map_err(|_| err)
            } else {
                Err(err)
            }
        }
    }
}

async fn handle_server_message(
    pending: &StdMutex<HashMap<RequestId, PendingRequest>>,
    event_tx: &mpsc::Sender<RpcClientEvent>,
    message: JSONRPCMessage,
) -> Result<(), String> {
    match message {
        JSONRPCMessage::Response(JSONRPCResponse { id, result }) => {
            if let Some(pending) = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id)
            {
                let _ = pending.response.send(RpcCompletion::new(Ok(result)));
            }
        }
        JSONRPCMessage::Error(JSONRPCError { id, error }) => {
            if let Some(pending) = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id)
            {
                let _ = pending
                    .response
                    .send(RpcCompletion::new(Err(RpcCallError::Server(error))));
            }
        }
        JSONRPCMessage::Notification(notification) => {
            let _ = event_tx
                .send(RpcClientEvent::Notification(notification))
                .await;
        }
        JSONRPCMessage::Request(request) => {
            event_tx
                .send(RpcClientEvent::Request {
                    request,
                    request_span: tracing::Span::none(),
                })
                .await
                .map_err(|_| "RPC client event receiver closed".to_string())?;
        }
    }

    Ok(())
}

fn drain_pending(pending: &StdMutex<HashMap<RequestId, PendingRequest>>) {
    let pending = {
        let mut pending = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending
            .drain()
            .map(|(_, pending)| pending)
            .collect::<Vec<_>>()
    };
    for pending in pending {
        let _ = pending
            .response
            .send(RpcCompletion::new(Err(RpcCallError::Closed)));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use codex_exec_server_protocol::JSONRPCMessage;
    use codex_exec_server_protocol::JSONRPCNotification;
    use codex_exec_server_protocol::JSONRPCRequest;
    use codex_exec_server_protocol::JSONRPCResponse;
    use codex_exec_server_protocol::RequestId;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use pretty_assertions::assert_eq;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::io::BufReader;
    use tokio::sync::mpsc;
    use tokio::task::JoinSet;
    use tokio::time::timeout;
    use tracing::Instrument;
    use tracing_subscriber::filter::filter_fn;
    use tracing_subscriber::prelude::*;

    use super::MAX_IN_FLIGHT_REGULAR_CALLS;
    use super::RESERVED_OUTBOUND_CONTROL_MESSAGES;
    use super::RpcCallError;
    use super::RpcCallTimeout;
    use super::RpcClient;
    use super::RpcClientEvent;
    use super::RpcNotificationSender;
    use crate::connection::JsonRpcConnection;
    use crate::connection::JsonRpcConnectionEvent;
    use crate::connection::JsonRpcTransport;
    use crate::rpc::binary_response::BinaryFrame;

    #[tokio::test(start_paused = true)]
    async fn binary_frame_times_out_behind_a_queued_reply() {
        let (tx, _rx) = mpsc::channel(/*buffer*/ 1);
        let notifications = RpcNotificationSender::new(tx);
        notifications
            .response(RequestId::Integer(1), serde_json::Value::Null)
            .await
            .expect("fill the writer queue");

        let send = notifications.binary_frame(BinaryFrame {
            id: 2,
            content_length: Some(0),
            data: Default::default(),
        });
        let start = tokio::time::Instant::now();
        let error = timeout(Duration::from_secs(31), send)
            .await
            .expect("queue wait must respect the stream stall timeout")
            .expect_err("writer is still full");
        assert_eq!(error.message, "response stream stalled");
        assert!(start.elapsed() >= Duration::from_secs(30));
    }

    #[tokio::test]
    async fn best_effort_notifications_preserve_outbound_control_capacity() {
        let (outgoing_tx, _outgoing_rx) = mpsc::channel(RESERVED_OUTBOUND_CONTROL_MESSAGES + 2);
        let notifications = RpcNotificationSender::new(outgoing_tx);

        assert!(notifications.try_notify("network/policyDecision", &serde_json::json!({"n": 1})));
        assert!(notifications.try_notify("network/policyDecision", &serde_json::json!({"n": 2})));
        assert!(!notifications.try_notify("network/policyDecision", &serde_json::json!({"n": 3})));
        notifications
            .response(RequestId::Integer(7), serde_json::json!({"ok": true}))
            .await
            .expect("reserved capacity must remain available for controller responses");
    }

    async fn read_jsonrpc_line<R>(lines: &mut tokio::io::Lines<BufReader<R>>) -> JSONRPCMessage
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let next_line = timeout(Duration::from_secs(1), lines.next_line()).await;
        let line_result = match next_line {
            Ok(line_result) => line_result,
            Err(err) => panic!("timed out waiting for JSON-RPC line: {err}"),
        };
        let maybe_line = match line_result {
            Ok(maybe_line) => maybe_line,
            Err(err) => panic!("failed to read JSON-RPC line: {err}"),
        };
        let line = match maybe_line {
            Some(line) => line,
            None => panic!("server connection closed before JSON-RPC line arrived"),
        };
        match serde_json::from_str::<JSONRPCMessage>(&line) {
            Ok(message) => message,
            Err(err) => panic!("failed to parse JSON-RPC line: {err}"),
        }
    }

    async fn write_jsonrpc_line<W>(writer: &mut W, message: JSONRPCMessage)
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let encoded = match serde_json::to_string(&message) {
            Ok(encoded) => encoded,
            Err(err) => panic!("failed to encode JSON-RPC message: {err}"),
        };
        if let Err(err) = writer.write_all(format!("{encoded}\n").as_bytes()).await {
            panic!("failed to write JSON-RPC line: {err}");
        }
    }

    #[tokio::test]
    async fn inbound_request_span_stays_open_until_event_consumption() {
        let span_exporter = InMemorySpanExporter::default();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(span_exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::layer()
                .with_tracer(tracer_provider.tracer("exec-server-test"))
                .with_filter(filter_fn(codex_otel::OtelProvider::trace_export_filter)),
        );
        let _subscriber = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let (outgoing_tx, _outgoing_rx) = tokio::sync::mpsc::channel(/*buffer*/ 1);
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::channel(/*buffer*/ 1);
        let (_disconnected_tx, disconnected_rx) = tokio::sync::watch::channel(/*init*/ false);
        let connection = JsonRpcConnection {
            outgoing_tx,
            incoming_rx,
            disconnected_rx,
            task_handles: Vec::new(),
            transport: JsonRpcTransport::Plain,
        };
        let (_client, mut events_rx) = RpcClient::new(connection);

        incoming_tx
            .send(JsonRpcConnectionEvent::message(JSONRPCMessage::Request(
                JSONRPCRequest {
                    id: RequestId::Integer(1),
                    method: "test/callback".to_string(),
                    params: None,
                    trace: None,
                },
            )))
            .await
            .expect("queue inbound client request");
        timeout(Duration::from_secs(1), async {
            while events_rx.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("inbound request should enter the client event queue");
        assert!(
            span_exporter
                .get_finished_spans()
                .expect("request span export")
                .is_empty(),
            "the request span must remain open until the client consumes the event"
        );

        let Some(RpcClientEvent::Request {
            request,
            request_span,
        }) = events_rx.recv().await
        else {
            panic!("expected an inbound client request");
        };
        assert_eq!(request.method, "test/callback");
        request_span.record("otel.name", "test/callback");
        drop(request_span);

        tracer_provider.force_flush().expect("flush traces");
        let spans = span_exporter.get_finished_spans().expect("span export");
        assert!(
            spans
                .iter()
                .any(|span| span.name.as_ref() == "test/callback"),
            "the request span should cover the complete event queue wait"
        );
    }

    #[tokio::test]
    async fn rpc_client_matches_out_of_order_responses_by_request_id() {
        let (client_stdin, server_reader) = tokio::io::duplex(4096);
        let (mut server_writer, client_stdout) = tokio::io::duplex(4096);
        let connection =
            JsonRpcConnection::from_stdio(client_stdout, client_stdin, "test-rpc".to_string());
        let (client, _events_rx) = RpcClient::new(connection);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_reader).lines();

            let first = read_jsonrpc_line(&mut lines).await;
            let second = read_jsonrpc_line(&mut lines).await;
            let (slow_request, fast_request) = match (first, second) {
                (
                    JSONRPCMessage::Request(first_request),
                    JSONRPCMessage::Request(second_request),
                ) if first_request.method == "slow" && second_request.method == "fast" => {
                    (first_request, second_request)
                }
                (
                    JSONRPCMessage::Request(first_request),
                    JSONRPCMessage::Request(second_request),
                ) if first_request.method == "fast" && second_request.method == "slow" => {
                    (second_request, first_request)
                }
                _ => panic!("expected slow and fast requests"),
            };

            write_jsonrpc_line(
                &mut server_writer,
                JSONRPCMessage::Response(JSONRPCResponse {
                    id: fast_request.id,
                    result: serde_json::json!({ "value": "fast" }),
                }),
            )
            .await;
            write_jsonrpc_line(
                &mut server_writer,
                JSONRPCMessage::Response(JSONRPCResponse {
                    id: slow_request.id,
                    result: serde_json::json!({ "value": "slow" }),
                }),
            )
            .await;
        });

        let slow_params = serde_json::json!({ "n": 1 });
        let fast_params = serde_json::json!({ "n": 2 });
        let (slow, fast) = tokio::join!(
            client.call::<_, serde_json::Value>("slow", &slow_params),
            client.call::<_, serde_json::Value>("fast", &fast_params),
        );

        let slow = slow.unwrap_or_else(|err| panic!("slow request failed: {err:?}"));
        let fast = fast.unwrap_or_else(|err| panic!("fast request failed: {err:?}"));
        assert_eq!(slow, serde_json::json!({ "value": "slow" }));
        assert_eq!(fast, serde_json::json!({ "value": "fast" }));

        assert_eq!(client.pending_request_count().await, 0);

        if let Err(err) = server.await {
            panic!("server task failed: {err}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rpc_client_call_has_no_implicit_deadline() {
        let (client_stdin, server_reader) = tokio::io::duplex(4096);
        let (mut server_writer, client_stdout) = tokio::io::duplex(4096);
        let connection =
            JsonRpcConnection::from_stdio(client_stdout, client_stdin, "test-rpc".to_string());
        let (client, _events_rx) = RpcClient::new(connection);
        let mut lines = BufReader::new(server_reader).lines();

        let params = serde_json::json!({});
        let call = client.call::<_, serde_json::Value>("slow", &params);
        tokio::pin!(call);
        assert!(futures::poll!(call.as_mut()).is_pending());
        let request = match read_jsonrpc_line(&mut lines).await {
            JSONRPCMessage::Request(request) => request,
            other => panic!("expected JSON-RPC request, got {other:?}"),
        };

        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(futures::poll!(call.as_mut()).is_pending());

        let expected = serde_json::json!({ "value": "done" });
        write_jsonrpc_line(
            &mut server_writer,
            JSONRPCMessage::Response(JSONRPCResponse {
                id: request.id,
                result: expected.clone(),
            }),
        )
        .await;
        assert_eq!(call.await.expect("RPC response"), expected);
    }

    #[tokio::test]
    async fn rpc_client_timeout_removes_pending_request() {
        let (client_stdin, server_reader) = tokio::io::duplex(4096);
        let (server_writer, client_stdout) = tokio::io::duplex(4096);
        let (release_server_tx, release_server_rx) = tokio::sync::oneshot::channel();
        let connection =
            JsonRpcConnection::from_stdio(client_stdout, client_stdin, "test-rpc".to_string());
        let (client, _events_rx) = RpcClient::new(connection);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_reader).lines();
            let request = read_jsonrpc_line(&mut lines).await;
            assert!(matches!(request, JSONRPCMessage::Request(_)));
            let _server_writer = server_writer;
            let _ = release_server_rx.await;
        });

        let call_timeout = Duration::from_millis(10);
        let result = client
            .call_with_timeout::<_, serde_json::Value>("slow", &serde_json::json!({}), call_timeout)
            .await;
        assert!(matches!(
            result,
            Err(super::RpcCallError::TimedOut { method, timeout })
                if method == "slow" && timeout == call_timeout
        ));
        assert_eq!(client.pending_request_count().await, 0);

        let _ = release_server_tx.send(());
        if let Err(err) = server.await {
            panic!("server task failed: {err}");
        }
    }

    #[tokio::test]
    async fn rpc_client_cancellation_removes_pending_request_without_further_traffic() {
        let (client_stdin, server_reader) = tokio::io::duplex(/*max_buf_size*/ 4096);
        let (_server_writer, client_stdout) = tokio::io::duplex(/*max_buf_size*/ 4096);
        let connection =
            JsonRpcConnection::from_stdio(client_stdout, client_stdin, "test-rpc".to_string());
        let (client, _events_rx) = RpcClient::new(connection);
        let params = serde_json::json!({});
        let mut call = Box::pin(client.call::<_, serde_json::Value>("waiting", &params));
        let mut lines = BufReader::new(server_reader).lines();

        tokio::select! {
            message = read_jsonrpc_line(&mut lines) => {
                assert!(matches!(message, JSONRPCMessage::Request(_)));
            }
            result = &mut call => panic!("call completed without a response: {result:?}"),
        }
        assert_eq!(client.pending_request_count().await, 1);

        drop(call);

        assert_eq!(client.pending_request_count().await, 0);
    }

    #[tokio::test]
    async fn rpc_client_bounds_in_flight_calls_and_preserves_cleanup() {
        let (outgoing_tx, outgoing_rx) = tokio::sync::mpsc::channel(/*buffer*/ 1);
        outgoing_tx
            .send(JSONRPCMessage::Notification(JSONRPCNotification {
                method: "blocker".to_string(),
                params: None,
            }))
            .await
            .expect("outbound queue should accept the blocker");
        let (incoming_tx, incoming_rx) = tokio::sync::mpsc::channel(MAX_IN_FLIGHT_REGULAR_CALLS);
        let (_disconnected_tx, disconnected_rx) = tokio::sync::watch::channel(/*init*/ false);
        let connection = JsonRpcConnection {
            outgoing_tx,
            incoming_rx,
            disconnected_rx,
            task_handles: Vec::new(),
            transport: JsonRpcTransport::Plain,
        };
        let (client, _events_rx) = RpcClient::new(connection);
        let client = Arc::new(client);
        let mut calls = JoinSet::new();

        for index in 0..MAX_IN_FLIGHT_REGULAR_CALLS {
            let client = Arc::clone(&client);
            calls.spawn(async move {
                client
                    .call::<_, serde_json::Value>("pending", &serde_json::json!({ "index": index }))
                    .await
            });
        }
        timeout(Duration::from_secs(1), async {
            while client.pending_request_count().await < MAX_IN_FLIGHT_REGULAR_CALLS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending requests should reach the regular limit");

        for request_id in 1..=MAX_IN_FLIGHT_REGULAR_CALLS {
            incoming_tx
                .send(JsonRpcConnectionEvent::Message(JSONRPCMessage::Response(
                    JSONRPCResponse {
                        id: RequestId::Integer(
                            i64::try_from(request_id).expect("request id should fit in i64"),
                        ),
                        result: serde_json::json!({}),
                    },
                )))
                .await
                .expect("reader should accept the spoofed response");
        }
        timeout(Duration::from_secs(1), async {
            while client.pending_request_count().await != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("spoofed responses should drain response routing");

        let params = serde_json::json!({});
        let overflow = client.call::<_, serde_json::Value>("overflow", &params);
        tokio::pin!(overflow);
        assert!(matches!(
            futures::poll!(overflow.as_mut()),
            std::task::Poll::Ready(Err(RpcCallError::PendingRequestLimitExceeded { limit }))
                if limit == MAX_IN_FLIGHT_REGULAR_CALLS
        ));

        let cleanup_client = Arc::clone(&client);
        calls.spawn(async move {
            let params = serde_json::json!({});
            cleanup_client
                .call_for_cleanup::<_, serde_json::Value>("cleanup", &params, RpcCallTimeout::None)
                .await
        });
        timeout(Duration::from_secs(1), async {
            while client.pending_request_count().await != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup request should use the reserved capacity");

        let cleanup_params = serde_json::json!({});
        let cleanup_overflow = timeout(
            Duration::from_secs(1),
            client.call_for_cleanup::<_, serde_json::Value>(
                "cleanup-overflow",
                &cleanup_params,
                RpcCallTimeout::None,
            ),
        )
        .await
        .expect("cleanup circuit breaker should not block");
        assert!(matches!(cleanup_overflow, Err(RpcCallError::Closed)));
        assert!(client.is_disconnected());
        assert_eq!(client.pending_request_count().await, 0);

        drop(outgoing_rx);
        while let Some(call) = calls.join_next().await {
            assert!(matches!(
                call.expect("pending call task should join"),
                Err(RpcCallError::Closed)
            ));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_client_propagates_current_trace_context() {
        let span_exporter = InMemorySpanExporter::default();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(span_exporter)
            .build();
        let tracer = tracer_provider.tracer("exec-server-test");
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::layer()
                .with_tracer(tracer)
                .with_filter(filter_fn(codex_otel::OtelProvider::trace_export_filter)),
        );
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        let parent_span = tracing::info_span!("outbound-parent");
        let expected_trace = codex_otel::span_w3c_trace_context(&parent_span)
            .expect("parent span should have trace context");

        let (client_stdin, server_reader) = tokio::io::duplex(4096);
        let (mut server_writer, client_stdout) = tokio::io::duplex(4096);
        let connection =
            JsonRpcConnection::from_stdio(client_stdout, client_stdin, "test-rpc".to_string());
        let (client, _events_rx) = RpcClient::new(connection);

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_reader).lines();
            let request = match read_jsonrpc_line(&mut lines).await {
                JSONRPCMessage::Request(request) => request,
                other => panic!("expected JSON-RPC request, got {other:?}"),
            };
            write_jsonrpc_line(
                &mut server_writer,
                JSONRPCMessage::Response(JSONRPCResponse {
                    id: request.id.clone(),
                    result: serde_json::json!({}),
                }),
            )
            .await;
            request.trace
        });

        let response = client
            .call::<_, serde_json::Value>("traced", &serde_json::json!({}))
            .instrument(parent_span)
            .await
            .expect("RPC response");
        assert_eq!(response, serde_json::json!({}));
        let trace = server.await.expect("server task").expect("trace context");
        let expected_traceparent = expected_trace
            .traceparent
            .as_deref()
            .expect("parent traceparent");
        let traceparent = trace.traceparent.as_deref().expect("request traceparent");
        let expected_parts = expected_traceparent.split('-').collect::<Vec<_>>();
        let parts = traceparent.split('-').collect::<Vec<_>>();
        assert_eq!(parts[1], expected_parts[1]);
        assert_ne!(parts[2], expected_parts[2]);
        assert_eq!(trace.tracestate, expected_trace.tracestate);
    }
}
