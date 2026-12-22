use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_code_mode_protocol::CellId;
use codex_code_mode_protocol::CodeModeOutputTruncation;
use codex_code_mode_protocol::CodeModeSession;
use codex_code_mode_protocol::CodeModeSessionCellExecutionLimits;
use codex_code_mode_protocol::CodeModeSessionDelegate;
use codex_code_mode_protocol::CodeModeSessionOptions;
use codex_code_mode_protocol::CodeModeSessionProvider;
use codex_code_mode_protocol::CodeModeSessionProviderFuture;
use codex_code_mode_protocol::CodeModeSessionResultFuture;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::StartedCell;
use codex_code_mode_protocol::TerminateRequest;
use codex_code_mode_protocol::WaitOutcome;
use codex_code_mode_protocol::WaitRequest;
use codex_code_mode_protocol::grpc;
use codex_code_mode_protocol::grpc::code_mode_host_client::CodeModeHostClient;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use futures::TryFutureExt;
use rand::Rng;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tonic::transport::Channel;
use tracing::Instrument;

pub use self::deadline::GrpcSessionOpenError;
use self::deadline::RequestError;
use self::operations::WaitSlot;
use self::state::ClosedCell;
use self::state::SessionState;
use self::transport::GrpcTransport;
use self::transport::SharedTransport;

mod callbacks;
mod completion;
mod conversion;
mod deadline;
mod generation;
mod operations;
mod process_metrics;
mod reconnect;
mod state;
mod transport;

type GrpcClient = CodeModeHostClient<GrpcTransport>;
type ShutdownResultReceiver = watch::Receiver<Option<Result<(), String>>>;

async fn wait_for_watch<T>(
    mut result_rx: watch::Receiver<Option<Result<T, String>>>,
) -> Result<T, String>
where
    T: Clone,
{
    loop {
        if let Some(result) = result_rx.borrow().clone() {
            return result;
        }
        result_rx
            .changed()
            .await
            .map_err(|_| "code-mode session transition stopped".to_string())?;
    }
}

/// Request extension for calls with special host lifecycle requirements.
/// Untagged calls need a running host and keep it active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrpcCallKind {
    /// Opens a session and may start or replace the host.
    Admission,
    /// Samples a running host without extending its lifetime.
    Observation,
}

const SHUTDOWN_ERROR: &str = "code mode session is shutting down";
const ROUTE_HEADER: &str = "x-code-mode-route";
// Bound result-delivery RPCs, not running tools. A full completion burst can
// exhaust HTTP/2's small-DATA-frame budget and disconnect every shared session.
const MAX_IN_FLIGHT_COMPLETIONS: usize = 64;

fn inject_span_traceparent<T>(request: &mut tonic::Request<T>, span: &tracing::Span) {
    if let Some(traceparent) =
        codex_otel::span_w3c_trace_context(span).and_then(|trace| trace.traceparent)
        && let Ok(traceparent) = traceparent.parse()
    {
        request.metadata_mut().insert("traceparent", traceparent);
    }
}

/// Creates code-mode sessions over an HTTP/2 gRPC connection.
///
/// Metrics requests do not open sessions, retry RPCs, or explicitly reset the
/// connection. URL providers may initialize their client or establish a network
/// connection; caller-supplied channels and transports retain their reconnect
/// policy. Preventing child creation requires a process-owned transport.
#[derive(Clone)]
pub struct GrpcCodeModeSessionProvider {
    transport: Arc<SharedTransport>,
    completion_permits: Arc<Semaphore>,
    // Reloaded threads share this counter rather than reusing a cell namespace.
    next_generation: Arc<AtomicU64>,
}

impl GrpcCodeModeSessionProvider {
    /// Connects lazily to an `http://`, `https://`, or `unix://` gRPC endpoint.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self::with_http_client_factory(
            endpoint,
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        )
    }

    /// Connects using the application's resolved outbound proxy and custom CA policy.
    pub fn with_http_client_factory(
        endpoint: impl Into<String>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        Self::from_transport(SharedTransport::new(endpoint.into(), http_client_factory))
    }

    /// Uses an existing channel, including channels backed by custom transports.
    pub fn with_channel(channel: Channel) -> Self {
        Self::from_transport(SharedTransport::with_channel(channel))
    }

    /// Uses a caller-owned transport, which can prevent observation RPCs from
    /// starting or replacing process-owned connections.
    pub fn with_transport<T>(transport: T) -> Self
    where
        T: tower::Service<
                tonic::codegen::http::Request<tonic::body::Body>,
                Response = tonic::codegen::http::Response<tonic::body::Body>,
                Error = tonic::Status,
            > + Clone
            + Send
            + Sync
            + 'static,
        T::Future: Send + 'static,
    {
        Self::from_transport(SharedTransport::with_transport(
            tower::util::BoxCloneSyncService::new(transport),
        ))
    }

    fn from_transport(transport: SharedTransport) -> Self {
        Self {
            transport: Arc::new(transport),
            completion_permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT_COMPLETIONS)),
            next_generation: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Opens a new session and preserves the terminal admission status for the caller.
    pub async fn open_session(
        &self,
        options: CodeModeSessionOptions,
    ) -> Result<Arc<dyn CodeModeSession>, GrpcSessionOpenError> {
        let session = Arc::new(reconnect::ReconnectableSession::new(self.clone(), options));
        session.initialize().await?;
        Ok(session)
    }

    #[tracing::instrument(name = "code_mode.grpc.open_binding", level = "info", skip_all)]
    async fn open_binding(
        &self,
        options: &CodeModeSessionOptions,
        pinned_mode: Option<CodeModeOutputTruncation>,
    ) -> Result<Arc<GrpcCodeModeSession>, GrpcSessionOpenError> {
        let client = deadline::startup("transport connection", self.transport.client()).await?;
        let requested_mode = pinned_mode.unwrap_or(options.output_truncation);
        let limits = &options.cell_execution_limits;
        let limits = grpc::SessionCellExecutionLimits {
            max_yield_time_ms: limits.max_yield_time_ms,
            max_heap_size_bytes: limits
                .max_heap_size_bytes
                .map(u64::try_from)
                .transpose()
                .map_err(|error| format!("invalid code-mode heap size limit: {error}"))?,
        };
        let cell_execution_limits = (limits.max_yield_time_ms.is_some()
            || limits.max_heap_size_bytes.is_some())
        .then_some(limits);
        let open_session_span = tracing::info_span!("code_mode.grpc.open_session");
        let operation = "session opening";
        let (lease, first, route) = deadline::enforce(operation, Duration::ZERO, async {
            let mut retries = 0;
            loop {
                let mut request = tonic::Request::new(grpc::OpenSessionRequest {
                    heartbeat_interval_s: options.heartbeat_interval_s,
                    max_pending_delegate_calls: Some(
                        codex_code_mode_protocol::host::MAX_PENDING_DELEGATE_CALLS as u32,
                    ),
                    cell_execution_limits,
                    output_truncation: match requested_mode {
                        CodeModeOutputTruncation::Client => None,
                        CodeModeOutputTruncation::Server => {
                            Some(grpc::OutputTruncation::Server.into())
                        }
                    },
                });
                request.extensions_mut().insert(GrpcCallKind::Admission);
                inject_span_traceparent(&mut request, &open_session_span);
                let result = async {
                    let response = client.as_ref().clone().open_session(request).await?;
                    let route = response.metadata().get(ROUTE_HEADER).cloned();
                    if route
                        .as_ref()
                        .is_some_and(|value| value.as_bytes().len() > 256)
                    {
                        return Err(tonic::Status::invalid_argument(
                            "session routing token is too long",
                        ));
                    }
                    let mut lease = response.into_inner();
                    let first = lease.message().await?.ok_or_else(|| {
                        tonic::Status::unavailable("session lease ended before opening")
                    })?;
                    Ok::<_, tonic::Status>((lease, first, route))
                }
                .await;
                let Err(error) = &result else { return result };
                if retries == 4
                    || !matches!(
                        error.code(),
                        tonic::Code::Unavailable | tonic::Code::ResourceExhausted
                    )
                {
                    return result;
                }
                // No execution has started, and dropping a failed lease releases
                // any partial admission. Never apply these retries to Execute.
                tracing::warn!(%error, retry = retries + 1, "retrying code-mode session admission");
                if retries > 0 {
                    let delay_ms = 50_u64 << (retries - 1);
                    let jitter = rand::rng().random_range(0.9..1.1);
                    let delay = Duration::from_millis((delay_ms as f64 * jitter) as u64);
                    tokio::time::sleep(delay).await;
                }
                retries += 1;
            }
        })
        .instrument(open_session_span.clone())
        .await
        .map_err(|error| match error {
            RequestError::Failed(status) => GrpcSessionOpenError::AdmissionStatus {
                code: status.code(),
                message: deadline::failure(operation, status),
            },
            RequestError::TimedOut(reason) => GrpcSessionOpenError::AdmissionTimeout(reason),
        })?;
        let Some(grpc::session_event::Event::Opened(opened)) = first.event else {
            return Err("gRPC code-mode session lease omitted its opening event".into());
        };
        validate_identifier(&opened.session_id, "session ID")?;
        let host_mode =
            grpc::OutputTruncation::try_from(opened.output_truncation.unwrap_or_default())
                .map_err(|_| "gRPC code-mode host returned an unknown output truncation mode")?;
        let output_truncation = match host_mode {
            grpc::OutputTruncation::Unspecified | grpc::OutputTruncation::Client => {
                CodeModeOutputTruncation::Client
            }
            grpc::OutputTruncation::Server => CodeModeOutputTruncation::Server,
        };
        if output_truncation == CodeModeOutputTruncation::Server
            && requested_mode == CodeModeOutputTruncation::Client
        {
            return Err(format!(
                "gRPC code-mode host selected {output_truncation:?} output truncation, requested {requested_mode:?}"
            ).into());
        }
        if pinned_mode.is_some_and(|previous| previous != output_truncation) {
            // Dropping the opening lease releases this incompatible session before subscribing.
            return Err(
                "gRPC code-mode host changed the session output truncation mode on reconnect"
                    .into(),
            );
        }

        let inner = Arc::new(SessionInner {
            catalog: opened.supports_catalog_revision.then(Default::default),
            supports_tool_catalog_signature: opened.supports_tool_catalog_signature,
            supports_namespace_instructions: opened.supports_namespace_instructions,
            id: opened.session_id,
            output_truncation,
            route,
            runtime: tokio::runtime::Handle::current(),
            state: Mutex::new(SessionState::with_client(client)),
            wait_slots: Mutex::new(HashMap::new()),
            shutdown_requested: AtomicBool::new(false),
            shutdown_result: Mutex::new(None),
            stopped: CancellationToken::new(),
            stream_tasks: TaskTracker::new(),
            completion_permits: Arc::clone(&self.completion_permits),
            _transport: Arc::clone(&self.transport),
        });
        let mut opening = OpeningSession {
            inner: Some(Arc::clone(&inner)),
        };
        inner.spawn_session_events(lease);

        let subscribe_span = tracing::info_span!(
            "code_mode.grpc.subscribe_to_tool_calls",
            session.id = %inner.id,
        );
        let mut request = inner.request(grpc::SubscribeToToolCallsRequest {
            heartbeat_interval_s: options.heartbeat_interval_s,
            session_id: inner.id.clone(),
            tool_names: Vec::new(),
        });
        inject_span_traceparent(&mut request, &subscribe_span);
        let mut client = inner.client()?;
        let response =
            match deadline::startup("tool subscription", client.subscribe_to_tool_calls(request))
                .instrument(subscribe_span)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    let _ = wait_for_watch(inner.request_shutdown()).await;
                    return Err(error.into());
                }
            };
        inner.spawn_tool_subscription(response.into_inner());
        inner.require_open()?;
        opening.inner = None;
        Ok(Arc::new(GrpcCodeModeSession { inner }))
    }
}

impl CodeModeSessionProvider for GrpcCodeModeSessionProvider {
    fn sample_process_metrics(
        &self,
    ) -> CodeModeSessionResultFuture<'_, codex_code_mode_protocol::CodeModeProcessMetricsSample>
    {
        Box::pin(process_metrics::sample(self))
    }

    fn create_session(&self) -> CodeModeSessionProviderFuture<'_> {
        self.create_session_with_limits(CodeModeSessionCellExecutionLimits::default())
    }

    fn create_session_with_limits<'a>(
        &'a self,
        limits: CodeModeSessionCellExecutionLimits,
    ) -> CodeModeSessionProviderFuture<'a> {
        self.create_session_with_options(CodeModeSessionOptions {
            cell_execution_limits: limits,
            ..CodeModeSessionOptions::default()
        })
    }

    fn create_session_with_options<'a>(
        &'a self,
        options: CodeModeSessionOptions,
    ) -> CodeModeSessionProviderFuture<'a> {
        Box::pin(
            self.open_session(options)
                .map_err(|error| error.to_string()),
        )
    }
}

struct GrpcCodeModeSession {
    inner: Arc<SessionInner>,
}

struct OpeningSession {
    inner: Option<Arc<SessionInner>>,
}

impl Drop for OpeningSession {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            inner.request_shutdown();
        } else {
            inner.close_state(/*failure*/ None);
        }
    }
}

impl CodeModeSession for GrpcCodeModeSession {
    fn output_truncation(&self) -> CodeModeOutputTruncation {
        self.inner.output_truncation
    }

    fn execute<'a>(
        &'a self,
        request: ExecuteRequest,
        delegate: Arc<dyn CodeModeSessionDelegate>,
        preempt: Option<CancellationToken>,
    ) -> CodeModeSessionResultFuture<'a, StartedCell> {
        Box::pin(self.inner.execute(request, delegate, preempt))
    }

    fn wait<'a>(
        &'a self,
        request: WaitRequest,
        preempt: Option<CancellationToken>,
    ) -> CodeModeSessionResultFuture<'a, WaitOutcome> {
        Box::pin(self.inner.wait(request, preempt))
    }

    fn terminate<'a>(
        &'a self,
        request: TerminateRequest,
    ) -> CodeModeSessionResultFuture<'a, WaitOutcome> {
        Box::pin(self.inner.terminate(request))
    }

    fn shutdown<'a>(&'a self) -> CodeModeSessionResultFuture<'a, ()> {
        Box::pin(wait_for_watch(self.inner.request_shutdown()))
    }
}

impl Drop for GrpcCodeModeSession {
    fn drop(&mut self) {
        self.inner.request_shutdown();
    }
}

pub(super) struct SessionInner {
    catalog: Option<Arc<tokio::sync::Mutex<crate::tool_catalog::Catalog>>>,
    supports_tool_catalog_signature: bool,
    supports_namespace_instructions: bool,
    pub(super) id: String,
    output_truncation: CodeModeOutputTruncation,
    // Affinity belongs to the session: parents and children may share a transport
    // while being admitted to different hosts. The token is opaque to Codex.
    route: Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
    runtime: tokio::runtime::Handle,
    state: Mutex<SessionState>,
    wait_slots: Mutex<HashMap<CellId, Weak<WaitSlot>>>,
    shutdown_requested: AtomicBool,
    shutdown_result: Mutex<Option<ShutdownResultReceiver>>,
    pub(super) stopped: CancellationToken,
    stream_tasks: TaskTracker,
    completion_permits: Arc<Semaphore>,
    _transport: Arc<SharedTransport>,
}

impl SessionInner {
    pub(super) fn client(&self) -> Result<GrpcClient, String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .client()
    }

    pub(super) fn request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if let Some(route) = &self.route {
            request.metadata_mut().insert(ROUTE_HEADER, route.clone());
        }
        request
    }

    pub(super) fn require_open(&self) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .require_open()?;
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(SHUTDOWN_ERROR.to_string());
        }
        Ok(())
    }

    pub(super) fn report_closed_cell(&self, cell: Option<ClosedCell>) {
        if let Some((cell_id, delegate)) = cell {
            self.wait_slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&cell_id);
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                delegate.cell_closed(&cell_id);
            }));
        }
    }

    pub(super) fn fail(&self, reason: String) {
        self.close_state(Some(reason));
    }

    fn close_state(&self, failure: Option<String>) {
        let cells = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            // Order failure with request_shutdown. Once shutdown starts,
            // CloseSession owns cleanup; a late error must not cancel its RPC.
            if failure.is_some() && self.shutdown_requested.load(Ordering::Acquire) {
                return;
            }
            state.close(failure)
        };
        self.stopped.cancel();
        self.stream_tasks.close();
        for cell_id in cells {
            self.report_closed_cell(Some(cell_id));
        }
    }

    fn request_shutdown(self: &Arc<Self>) -> ShutdownResultReceiver {
        {
            let _state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            self.shutdown_requested.store(true, Ordering::Release);
        }
        let mut result = self
            .shutdown_result
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(receiver) = result.as_ref() {
            return receiver.clone();
        }
        let (sender, receiver) = watch::channel(None);
        *result = Some(receiver.clone());
        let inner = Arc::clone(self);
        self.runtime.spawn(async move {
            let result = inner.drive_shutdown().await;
            sender.send_replace(Some(result));
        });
        receiver
    }

    async fn drive_shutdown(&self) -> Result<(), String> {
        let result = if let Ok(mut client) = self.client() {
            deadline::request(
                self,
                "session shutdown",
                Duration::ZERO,
                client.close_session(self.request(grpc::CloseSessionRequest {
                    session_id: self.id.clone(),
                })),
            )
            .await
            .map(|_| ())
        } else {
            Ok(())
        };
        self.close_state(/*failure*/ None);
        self.stream_tasks.wait().await;
        result
    }
}

fn validate_identifier(value: &str, field: &str) -> Result<(), String> {
    validate_identifier_with_limit(value, field, grpc::MAX_IDENTIFIER_BYTES)
}

fn validate_identifier_with_limit(value: &str, field: &str, maximum: usize) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("gRPC code-mode host returned an empty {field}"));
    }
    if value.len() > maximum {
        return Err(format!(
            "gRPC code-mode host returned {field} exceeding {maximum} bytes"
        ));
    }
    Ok(())
}
