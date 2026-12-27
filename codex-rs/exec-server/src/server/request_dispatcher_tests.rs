use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_exec_server_protocol::JSONRPCMessage;
use codex_exec_server_protocol::JSONRPCNotification;
use codex_exec_server_protocol::JSONRPCRequest;
use codex_exec_server_protocol::RequestId;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::models::PermissionProfile;
use codex_utils_path_uri::PathUri;
use opentelemetry::trace::SpanId;
use opentelemetry::trace::TraceId;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::time::timeout;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::prelude::*;

use super::ConcurrentRequestLimit;
use super::RequestDispatchMode;
use super::RequestDispatcher;
use super::RequestTaskResult;
use super::enqueue_stream_reply;
use crate::ExecServerRuntimeOptions;
use crate::FileSystemSandboxContext;
use crate::connection::JsonRpcConnectionEvent;
use crate::discover_v2::capability_manager::CapabilityManager;
use crate::protocol::EXEC_WRITE_METHOD;
use crate::protocol::FS_OPEN_METHOD;
use crate::protocol::FS_READ_FILE_METHOD;
use crate::protocol::FS_WRITE_BLOCK_METHOD;
use crate::protocol::FS_WRITE_FILE_METHOD;
use crate::protocol::FsOpenMode;
use crate::protocol::FsReadFileParams;
use crate::protocol::InitializeParams;
use crate::protocol::WireFsOpenParams;
use crate::protocol::WriteParams;
use crate::rpc::RpcNotificationSender;
use crate::rpc::RpcRouter;
use crate::rpc::RpcServerOutboundMessage;
use crate::rpc::binary_response::STREAM_CONTROL_METHOD;
use crate::rpc::binary_response::StreamControl;
use crate::rpc::binary_response::WINDOW;
use crate::rpc::invalid_request;
use crate::server::ExecServerHandler;
use crate::server::registry::build_router;
use crate::server::session_registry::SessionRegistry;
use crate::telemetry::ExecServerTelemetry;

/// Public limits reject values that cannot safely enable semaphore-backed concurrency.
#[test]
fn concurrent_request_limit_rejects_invalid_values() {
    assert_eq!(
        ConcurrentRequestLimit::new(/*max_concurrent_requests*/ 0),
        None
    );
    assert_eq!(
        ConcurrentRequestLimit::new(/*max_concurrent_requests*/ 1),
        None
    );
    assert_eq!(
        ConcurrentRequestLimit::new(Semaphore::MAX_PERMITS.saturating_add(1)),
        None
    );
    assert_eq!(
        ConcurrentRequestLimit::new(/*max_concurrent_requests*/ 2).map(ConcurrentRequestLimit::get),
        Some(2)
    );
}

/// CLI parsing keeps one request inline and bounds larger positive concurrency limits.
#[test]
fn request_dispatch_mode_parses_bounded_concurrency() {
    assert!(matches!("1".parse(), Ok(RequestDispatchMode::Inline)));
    assert!("0".parse::<RequestDispatchMode>().is_err());

    let oversized_limit = Semaphore::MAX_PERMITS.saturating_add(1).to_string();
    let mode = oversized_limit
        .parse::<RequestDispatchMode>()
        .expect("parse oversized concurrent request limit");
    let RequestDispatchMode::Concurrent {
        max_concurrent_requests,
    } = mode
    else {
        panic!("expected concurrent request dispatch");
    };
    assert_eq!(max_concurrent_requests.get(), Semaphore::MAX_PERMITS);
}

/// End-to-end request spans retain the wire method and inbound trace with bounded names.
#[test]
fn request_span_uses_bounded_name_wire_method_and_inbound_trace_parent() {
    let span_exporter = InMemorySpanExporter::default();
    let tracer_provider = SdkTracerProvider::builder()
        .with_simple_exporter(span_exporter.clone())
        .build();
    let tracer = tracer_provider.tracer("exec-server-test");
    let subscriber = tracing_subscriber::registry().with(
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            .with_filter(filter_fn(codex_otel::OtelProvider::trace_export_filter)),
    );
    let trace_id = TraceId::from_hex("00000000000000000000000000000001").expect("trace id");
    let parent_span_id = SpanId::from_hex("0000000000000002").expect("span id");
    let trace = codex_protocol::protocol::W3cTraceContext {
        traceparent: Some(format!("00-{trace_id}-{parent_span_id}-01")),
        tracestate: None,
    };

    let method = "custom/method";
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        let request = JSONRPCRequest {
            id: RequestId::Integer(1),
            method: method.to_string(),
            params: None,
            trace: Some(trace),
        };
        let JsonRpcConnectionEvent::QueuedRequest { request_span, .. } =
            JsonRpcConnectionEvent::message(JSONRPCMessage::Request(request))
        else {
            panic!("requests should start a server span before dispatch");
        };
        assert!(
            span_exporter
                .get_finished_spans()
                .expect("request span export")
                .is_empty(),
            "the request span must remain open while the request is waiting"
        );
        request_span.record("otel.name", "unknown");
        request_span.in_scope(|| {});
        drop(request_span);
    });

    tracer_provider.force_flush().expect("flush traces");
    let spans = span_exporter.get_finished_spans().expect("span export");
    assert_eq!(spans.len(), 1);
    let request_span = spans
        .iter()
        .find(|span| span.name.as_ref() == "unknown")
        .expect("unknown method span");
    assert_eq!(
        request_span
            .attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == "method")
            .map(|attribute| attribute.value.clone()),
        Some(opentelemetry::Value::String(method.into()))
    );
    assert_eq!(request_span.span_context.trace_id(), trace_id);
    assert_eq!(request_span.parent_span_id, parent_span_id);
}

/// Total request timing includes queueing without changing dispatch or queue timing.
#[tokio::test]
async fn request_queue_waits_for_dispatcher_admission_before_recording_telemetry() {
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

    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .expect("metrics client");
    let telemetry = ExecServerTelemetry::new(metrics.clone());
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(/*buffer*/ 1);
    let notifications = RpcNotificationSender::new(outgoing_tx.clone());
    let requests = notifications.request_sender();
    let handler = Arc::new(ExecServerHandler::new(
        SessionRegistry::new(telemetry.clone()),
        CapabilityManager::new(crate::LocalFileSystem::default()),
        notifications,
        ExecServerRuntimeOptions::new(
            std::env::current_exe().expect("current executable"),
            /*codex_linux_sandbox_exe*/ None,
        )
        .expect("runtime paths"),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    ));
    let mut router = RpcRouter::new();
    let (execution_started, mut execution_started_rx) = mpsc::unbounded_channel();
    let release_execution = Arc::new(Notify::new());
    let wait_for_execution_release = Arc::clone(&release_execution);
    let route_setup_duration = Duration::from_millis(200);
    router.request(
        "test/queued",
        move |_handler: Arc<ExecServerHandler>, _params: ()| {
            let execution_started = execution_started.clone();
            let release_execution = Arc::clone(&wait_for_execution_release);
            std::thread::sleep(route_setup_duration);
            async move {
                execution_started
                    .send(Instant::now())
                    .expect("report execution start");
                release_execution.notified().await;
                Ok::<_, codex_exec_server_protocol::JSONRPCErrorError>(())
            }
        },
    );
    let (_disconnected_tx, disconnected_rx) = watch::channel(/*init*/ false);
    let mut dispatcher = RequestDispatcher::new(
        Arc::new(router),
        handler,
        outgoing_tx,
        disconnected_rx,
        requests,
        telemetry,
        RequestDispatchMode::Concurrent {
            max_concurrent_requests: ConcurrentRequestLimit::new(
                /*max_concurrent_requests*/ 2,
            )
            .expect("valid request limit"),
        },
    );
    dispatcher.initialized = true;
    let admission = Arc::clone(
        &dispatcher
            .lanes
            .as_ref()
            .expect("concurrent request lanes")
            .ordinary,
    );
    let occupied_permits = admission
        .acquire_many_owned(/*n*/ 2)
        .await
        .expect("occupy the request admission lane");
    let JsonRpcConnectionEvent::QueuedRequest {
        request,
        request_span,
        queued_at,
    } = JsonRpcConnectionEvent::message(JSONRPCMessage::Request(JSONRPCRequest {
        id: RequestId::Integer(1),
        method: "test/queued".to_string(),
        params: None,
        trace: None,
    }))
    else {
        panic!("requests should start a server span before dispatch");
    };

    assert!(matches!(
        dispatcher
            .dispatch_request(request, request_span, queued_at)
            .await,
        RequestTaskResult::Completed
    ));
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(25)).await;

    assert!(
        span_exporter
            .get_finished_spans()
            .expect("request span export")
            .is_empty(),
        "the end-to-end request span must remain open before admission"
    );
    let queued_snapshot = metrics.snapshot().expect("queued metrics snapshot");
    assert!(
        !queued_snapshot
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .any(|metric| metric.name() == "exec_server_request_queue_duration_seconds"),
        "queue latency must not be recorded before request admission"
    );

    drop(occupied_permits);
    let execution_started_at = timeout(Duration::from_secs(1), execution_started_rx.recv())
        .await
        .expect("queued request should execute after admission")
        .expect("execution start timestamp");
    // The metrics start at receipt, before tracing opens the request span.
    let elapsed_at_execution = execution_started_at.duration_since(queued_at);
    assert!(
        span_exporter
            .get_finished_spans()
            .expect("executing span export")
            .is_empty(),
        "the same request span must remain open during execution"
    );

    let snapshot = metrics.snapshot().expect("metrics snapshot");
    let queue_metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == "exec_server_request_queue_duration_seconds")
        .expect("request queue duration metric");
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = queue_metric.data() else {
        panic!("request queue duration should be an f64 histogram");
    };
    let data_point = histogram
        .data_points()
        .next()
        .expect("request queue duration data point");
    let queue_duration = Duration::from_secs_f64(data_point.sum());

    assert_eq!(data_point.count(), 1);
    assert!(
        queue_duration >= Duration::from_millis(25),
        "queue latency should include the occupied admission lane"
    );
    assert_eq!(
        data_point
            .attributes()
            .find(|attribute| attribute.key.as_str() == "method")
            .map(|attribute| attribute.value.as_str().into_owned()),
        Some("test/queued".to_string())
    );

    release_execution.notify_one();
    let response = timeout(Duration::from_secs(1), outgoing_rx.recv())
        .await
        .expect("queued request should send its response")
        .expect("queued request response");
    assert!(matches!(
        response,
        RpcServerOutboundMessage::Response {
            request_id: RequestId::Integer(1),
            ..
        }
    ));
    assert!(matches!(
        dispatcher.join_next().await,
        RequestTaskResult::Completed
    ));

    let elapsed_after_completion = queued_at.elapsed();
    tracer_provider.force_flush().expect("flush traces");
    let spans = span_exporter.get_finished_spans().expect("span export");
    assert_eq!(spans.len(), 1);
    let request_span = spans.first().expect("end-to-end request span");
    assert_eq!(request_span.name.as_ref(), "test/queued");
    let request_duration = request_span
        .end_time
        .duration_since(request_span.start_time)
        .expect("request span should have a valid interval");
    assert!(
        request_duration >= route_setup_duration + Duration::from_millis(25),
        "the end-to-end request span should include route setup and the admission wait"
    );
    assert!(
        queue_duration + route_setup_duration <= elapsed_at_execution,
        "queue latency must exclude synchronous request decoding and route setup"
    );

    let [dispatch_duration, total_duration] =
        assert_request_completion(&metrics, "test/queued", "success");
    assert!(dispatch_duration >= route_setup_duration + Duration::from_millis(25));
    assert!(total_duration >= dispatch_duration);
    assert!(
        total_duration <= elapsed_after_completion,
        "total request timing must not add admission wait twice"
    );
    assert!(
        total_duration >= queue_duration + route_setup_duration,
        "total request timing must include admission and route setup exactly once"
    );

    metrics.shutdown().expect("shutdown metrics");
}

struct DispatcherFixture {
    metrics: MetricsClient,
    dispatcher: RequestDispatcher,
    outgoing_rx: mpsc::Receiver<RpcServerOutboundMessage>,
    disconnected_tx: watch::Sender<bool>,
}

fn dispatcher_fixture(
    router: RpcRouter<ExecServerHandler>,
    mode: RequestDispatchMode,
) -> DispatcherFixture {
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "codex-exec-server",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .expect("metrics client");
    let telemetry = ExecServerTelemetry::new(metrics.clone());
    let (outgoing_tx, outgoing_rx) = mpsc::channel(/*buffer*/ 1);
    let notifications = RpcNotificationSender::new(outgoing_tx.clone());
    let requests = notifications.request_sender();
    let handler = Arc::new(ExecServerHandler::new(
        SessionRegistry::new(telemetry.clone()),
        CapabilityManager::new(crate::LocalFileSystem::default()),
        notifications,
        ExecServerRuntimeOptions::new(
            std::env::current_exe().expect("current executable"),
            /*codex_linux_sandbox_exe*/ None,
        )
        .expect("runtime paths"),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    ));
    let (disconnected_tx, disconnected_rx) = watch::channel(/*init*/ false);
    let dispatcher = RequestDispatcher::new(
        Arc::new(router),
        handler,
        outgoing_tx,
        disconnected_rx,
        requests,
        telemetry,
        mode,
    );
    DispatcherFixture {
        metrics,
        dispatcher,
        outgoing_rx,
        disconnected_tx,
    }
}

async fn download_fixture() -> DispatcherFixture {
    let mut fixture = dispatcher_fixture(
        build_router(/*account_plugin_access*/ false),
        RequestDispatchMode::DEFAULT_CONCURRENT_REQUESTS
            .parse()
            .expect("default concurrent dispatch"),
    );
    let handler =
        Arc::get_mut(&mut fixture.dispatcher.handler).expect("only dispatcher owns handler");
    handler.enable_binary_responses(Default::default());
    handler
        .initialize(InitializeParams {
            client_name: "test".into(),
            resume_session_id: None,
        })
        .await
        .expect("initialize");
    handler.initialized().expect("initialized");
    fixture.dispatcher.initialized = true;
    fixture
}

// Exercise the same route as a buffered client and a negotiated streaming client.
// An invalid opt-in must never downgrade to an unrestricted or buffered read.
#[tokio::test]
async fn read_file_streaming_is_opt_in() -> anyhow::Result<()> {
    let mut fixture = download_fixture().await;
    let root = tempfile::tempdir()?;
    let path = root.path().canonicalize()?.join("content");
    std::fs::write(&path, b"x")?;
    let path = PathUri::from_host_native_path(&path)?;
    let sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::read_only(),
        PathUri::from_host_native_path(root.path().canonicalize()?)?,
    );
    let (_, route) = fixture
        .dispatcher
        .router
        .request_route("fs/readFile")
        .expect("read route");
    let read = |params| {
        route(
            Arc::clone(&fixture.dispatcher.handler),
            JSONRPCRequest {
                id: RequestId::Integer(1),
                method: "fs/readFile".into(),
                params: Some(params),
                trace: None,
            },
        )
    };
    for params in [
        serde_json::json!({"path": path}),
        serde_json::json!([path, null, null]),
        serde_json::json!({"path": path, "streamResponse": false}),
    ] {
        assert_eq!(
            read(params).await,
            Some(RpcServerOutboundMessage::Response {
                request_id: RequestId::Integer(1),
                result: serde_json::json!({"dataBase64": "eA=="}),
            })
        );
    }
    for params in [
        serde_json::json!({"path": path, "streamResponse": true, "followSymlinks": false}),
        serde_json::json!({"path": path, "streamResponse": true, "sandbox": sandbox}),
        serde_json::json!({"path": path, "streamResponse": true, "sandbox": sandbox, "followSymlinks": true}),
        serde_json::json!({"path": path, "streamResponse": "true"}),
        serde_json::json!({"path": path, "checkConfig": {"cwd": sandbox.cwd, "configPaths": [["permissions"]], "requirementsPaths": []}}),
        serde_json::json!({
            "path": path, "streamResponse": true, "sandbox": sandbox, "followSymlinks": false,
            "checkConfig": {"cwd": sandbox.cwd, "configPaths": [], "requirementsPaths": []},
        }),
    ] {
        assert!(matches!(
            read(params).await,
            Some(RpcServerOutboundMessage::Error { .. })
        ));
    }
    assert!(fixture.outgoing_rx.is_empty());
    let params = serde_json::json!({
        "path": path, "followSymlinks": false, "sandbox": sandbox, "streamResponse": true,
    });
    assert_eq!(
        read(params).await,
        Some(RpcServerOutboundMessage::Response {
            request_id: RequestId::Integer(1),
            result: serde_json::Value::Null,
        })
    );
    let RpcServerOutboundMessage::Binary(first) = fixture.outgoing_rx.try_recv()? else {
        anyhow::bail!("missing first frame");
    };
    assert_eq!(first.content_length, Some(1));
    assert_eq!(first.data.as_ref(), b"x");
    fixture.metrics.shutdown()?;
    Ok(())
}

#[tokio::test]
async fn malformed_download_controls_do_not_expose_values_to_the_dispatcher() {
    let fixture = download_fixture().await;
    let route = fixture
        .dispatcher
        .router
        .notification_route(STREAM_CONTROL_METHOD)
        .expect("control route");
    let mut errors = Vec::new();
    for params in [
        serde_json::json!({"private-variant": 5}),
        serde_json::json!({"consumed": "private-id"}),
        serde_json::json!({"cancel": "private-id"}),
    ] {
        let notification = JSONRPCNotification {
            method: STREAM_CONTROL_METHOD.into(),
            params: Some(params),
        };
        let result = route(Arc::clone(&fixture.dispatcher.handler), notification).await;
        errors.push(result.expect_err("invalid control"));
    }
    assert_eq!(errors, ["invalid parameters for rpc/streamControl"; 3]);
    fixture.metrics.shutdown().expect("shutdown metrics");
}

#[tokio::test]
async fn completed_downloads_still_count_against_the_outbound_window() -> anyhow::Result<()> {
    let mut fixture = download_fixture().await;
    let handler = &fixture.dispatcher.handler;
    let root = tempfile::tempdir()?;
    let file = root.path().canonicalize()?.join("one-block");
    std::fs::write(&file, b"content")?;
    let params = FsReadFileParams {
        path: PathUri::from_host_native_path(&file)?,
        follow_symlinks: Some(false),
        sandbox: Some(FileSystemSandboxContext::from_permission_profile(
            PermissionProfile::read_only(),
            PathUri::from_host_native_path(root.path().canonicalize()?)?,
        )),
    };
    let mut queued = Vec::new();
    for id in 0..WINDOW {
        let download = handler
            .reserve_response_stream(RequestId::Integer(id as i64))
            .expect("reserve");
        // Move each one-block reply into a second queue, without writing it out.
        handler
            .stream_file(download, params.clone(), /*check*/ None)
            .await
            .expect("download");
        let message = fixture.outgoing_rx.try_recv()?;
        assert!(matches!(message, RpcServerOutboundMessage::Binary(_)));
        queued.push(message);
    }
    let next = handler
        .reserve_response_stream(RequestId::Integer(-1))
        .expect("reader slot");
    let credit = next.next_block();
    tokio::pin!(credit);
    assert!(futures::poll!(&mut credit).is_pending());
    drop(queued.pop());
    assert!(matches!(
        futures::poll!(credit),
        std::task::Poll::Ready(Ok(_))
    ));
    fixture.metrics.shutdown()?;
    Ok(())
}

// The terminal reply shares the stream's deadline, even when the read itself
// completed just in time. A full writer queue must not restart the clock.
#[tokio::test(start_paused = true)]
async fn response_deadline_includes_waiting_for_a_stream_slot() -> anyhow::Result<()> {
    let mut router = RpcRouter::new();
    router.request(
        FS_READ_FILE_METHOD,
        |_: Arc<ExecServerHandler>, _: serde_json::Value| async {
            tokio::time::sleep(Duration::from_secs(595)).await;
            Ok(())
        },
    );
    let mut fixture = dispatcher_fixture(
        router,
        RequestDispatchMode::DEFAULT_CONCURRENT_REQUESTS.parse()?,
    );
    let dispatcher = &mut fixture.dispatcher;
    dispatcher.initialized = true;
    let permits = dispatcher.stream_tasks.available_permits();
    let held = Arc::clone(&dispatcher.stream_tasks)
        .acquire_many_owned(u32::try_from(permits)?)
        .await?;
    let request = JSONRPCRequest {
        id: RequestId::Integer(1),
        method: FS_READ_FILE_METHOD.into(),
        params: Some(serde_json::json!({"streamResponse": true})),
        trace: None,
    };
    let release = async {
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(held);
    };
    tokio::join!(
        dispatcher.dispatch_request(request, tracing::Span::none(), Instant::now()),
        release
    );
    // Only 590 seconds remain. The timeout can be delivered to this ready
    // writer without sending a late success or losing other requests.
    assert!(matches!(
        timeout(Duration::from_secs(591), dispatcher.join_next()).await?,
        RequestTaskResult::Completed
    ));
    assert_eq!(
        fixture.outgoing_rx.try_recv()?,
        RpcServerOutboundMessage::Error {
            request_id: RequestId::Integer(1),
            error: crate::rpc::internal_error("response stream timed out".into()),
        }
    );
    fixture.metrics.shutdown()?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn terminal_download_reply_uses_remaining_stream_time() -> anyhow::Result<()> {
    let mut router = RpcRouter::new();
    router.request(
        FS_READ_FILE_METHOD,
        |_: Arc<ExecServerHandler>, _: serde_json::Value| async {
            tokio::time::sleep(Duration::from_secs(599)).await;
            Ok(())
        },
    );
    let mut fixture = dispatcher_fixture(
        router,
        RequestDispatchMode::DEFAULT_CONCURRENT_REQUESTS.parse()?,
    );
    let dispatcher = &mut fixture.dispatcher;
    dispatcher.initialized = true;
    dispatcher
        .handle_malformed_message("fill the queue".into())
        .await;
    let request = JSONRPCRequest {
        id: RequestId::Integer(1),
        method: FS_READ_FILE_METHOD.into(),
        params: Some(serde_json::json!({"streamResponse": true})),
        trace: None,
    };
    dispatcher
        .dispatch_request(request, tracing::Span::none(), Instant::now())
        .await;
    assert!(
        timeout(Duration::from_millis(599_500), dispatcher.join_next())
            .await
            .is_err()
    );
    assert!(matches!(
        timeout(Duration::from_secs(1), dispatcher.join_next()).await?,
        RequestTaskResult::ConnectionClosed
    ));
    fixture.metrics.shutdown()?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn expired_read_can_report_an_error_but_not_success_to_a_ready_writer() {
    let (writer, mut rx) = mpsc::channel(/*buffer*/ 1);
    tokio::time::advance(Duration::from_micros(500)).await;
    let deadline = tokio::time::Instant::now() - Duration::from_micros(100);
    let success = RpcServerOutboundMessage::Response {
        request_id: RequestId::Integer(1),
        result: serde_json::Value::Null,
    };
    assert!(!enqueue_stream_reply(&writer, success, deadline).await);
    let failure = RpcServerOutboundMessage::Error {
        request_id: RequestId::Integer(1),
        error: crate::rpc::internal_error("response stream timed out".into()),
    };
    assert!(enqueue_stream_reply(&writer, failure.clone(), deadline).await);
    assert_eq!(rx.try_recv(), Ok(failure));
}

#[tokio::test(start_paused = true)]
async fn stalled_terminal_download_reply_closes_the_connection() -> anyhow::Result<()> {
    let mut fixture = download_fixture().await;
    let dispatcher = &mut fixture.dispatcher;
    // Fill the queue. Even a rejected stream needs to send a terminal reply.
    dispatcher
        .handle_malformed_message("bad request".into())
        .await;
    let request = JSONRPCRequest {
        id: RequestId::Integer(1),
        method: FS_READ_FILE_METHOD.into(),
        params: Some(serde_json::json!({"streamResponse": true})),
        trace: None,
    };
    dispatcher
        .dispatch_request(request, tracing::Span::none(), Instant::now())
        .await;
    assert!(
        timeout(Duration::from_secs(29), dispatcher.join_next())
            .await
            .is_err()
    );
    // The processor cannot poll join_next while sending an inline error.
    let unknown = JSONRPCRequest {
        id: RequestId::Integer(2),
        method: "unknown".into(),
        params: None,
        trace: None,
    };
    let dispatch = dispatcher.dispatch_request(unknown, tracing::Span::none(), Instant::now());
    assert!(matches!(
        timeout(Duration::from_secs(2), dispatch).await?,
        RequestTaskResult::ConnectionClosed
    ));
    fixture.metrics.shutdown()?;
    Ok(())
}

#[tokio::test]
async fn download_rejections_apply_backpressure_if_the_peer_stops_reading() -> anyhow::Result<()> {
    let mut fixture = download_fixture().await;
    let root = tempfile::tempdir()?;
    let params = serde_json::json!({
        "path": PathUri::from_host_native_path(root.path().join("file"))?,
        "followSymlinks": false,
        "sandbox": FileSystemSandboxContext::from_permission_profile(
            PermissionProfile::read_only(),
            PathUri::from_host_native_path(root.path())?,
        ),
        "streamResponse": true,
    });
    let _busy: Vec<_> = (0..4)
        .map(|id| {
            fixture
                .dispatcher
                .handler
                .reserve_response_stream(RequestId::Integer(id))
                .expect("reserve")
        })
        .collect();
    // Fill the only outbound slot and alternate malformed and over-capacity requests.
    fixture
        .dispatcher
        .handle_malformed_message("bad request".into())
        .await;
    let dispatch = async {
        for id in 4..36 {
            let request = JSONRPCRequest {
                id: RequestId::Integer(id),
                method: FS_READ_FILE_METHOD.into(),
                params: Some(if id % 2 == 0 {
                    params.clone()
                } else {
                    serde_json::json!({"streamResponse": true})
                }),
                trace: None,
            };
            if fixture
                .dispatcher
                .dispatch_request(request, tracing::Span::none(), Instant::now())
                .await
                == RequestTaskResult::ConnectionClosed
            {
                return RequestTaskResult::ConnectionClosed;
            }
        }
        RequestTaskResult::Completed
    };
    tokio::pin!(dispatch);
    assert!(futures::poll!(&mut dispatch).is_pending());
    fixture.disconnected_tx.send(true)?;
    assert!(matches!(
        timeout(Duration::from_secs(5), dispatch).await?,
        RequestTaskResult::ConnectionClosed
    ));
    fixture.metrics.shutdown()?;
    Ok(())
}

#[tokio::test]
async fn download_completion_records_open_failure_or_cancellation() -> anyhow::Result<()> {
    for expected in ["error", "canceled"] {
        let mut fixture = download_fixture().await;
        let root = tempfile::tempdir()?;
        let request = JSONRPCRequest {
            id: RequestId::Integer(1),
            method: FS_READ_FILE_METHOD.into(),
            params: Some(serde_json::json!({
                "path": PathUri::from_host_native_path(root.path().join("missing"))?,
                "followSymlinks": false,
                "sandbox": FileSystemSandboxContext::from_permission_profile(
                    PermissionProfile::read_only(),
                    PathUri::from_host_native_path(root.path())?,
                ),
                "streamResponse": true,
            })),
            trace: None,
        };
        fixture
            .dispatcher
            .dispatch_request(request, tracing::Span::none(), Instant::now())
            .await;
        // Cancel synchronously before the task runs on this current-thread runtime.
        if expected == "canceled" {
            fixture
                .dispatcher
                .handler
                .control_stream(StreamControl::Cancel(1));
        }
        assert!(matches!(
            timeout(Duration::from_secs(5), fixture.dispatcher.join_next()).await?,
            RequestTaskResult::Completed
        ));
        let reply = fixture.outgoing_rx.try_recv();
        if expected == "canceled" {
            assert!(matches!(reply, Err(mpsc::error::TryRecvError::Empty)));
        } else {
            assert!(matches!(reply, Ok(RpcServerOutboundMessage::Error { .. })));
        }
        assert_request_completion(&fixture.metrics, FS_READ_FILE_METHOD, expected);
        fixture.metrics.shutdown().expect("shutdown metrics");
    }
    Ok(())
}

fn assert_request_completion(metrics: &MetricsClient, method: &str, result: &str) -> [Duration; 2] {
    let snapshot = metrics.snapshot().expect("completed request metrics");
    let metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == "exec_server_requests_total")
        .expect("request counter");
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
        panic!("request counter should be a u64 sum");
    };
    let points: Vec<_> = sum.data_points().collect();
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].value(), 1, "record the completion only once");

    [
        "exec_server_request_duration_seconds",
        "exec_server_request_total_duration_seconds",
    ]
    .map(|name| {
        let metric = snapshot
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == name)
            .expect("request duration histogram");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
            panic!("request duration should be an f64 histogram");
        };
        let points: Vec<_> = histogram.data_points().collect();
        assert_eq!(points.len(), 1);
        let point = points[0];
        let attributes: BTreeMap<_, _> = point
            .attributes()
            .map(|attribute| {
                (
                    attribute.key.as_str().to_string(),
                    attribute.value.as_str().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            attributes,
            BTreeMap::from([
                ("method".to_string(), method.to_string()),
                ("result".to_string(), result.to_string()),
            ])
        );
        assert_eq!(point.count(), 1, "record each duration only once");
        Duration::from_secs_f64(point.sum())
    })
}

/// A replacement must wait for the previous block, even if its caller stopped waiting.
/// With two slots, queued writes must leave the second slot available for a read.
#[test_case::test_case(false; "named")]
#[test_case::test_case(true; "positional")]
#[tokio::test]
async fn concurrent_dispatch_orders_file_mutations_without_blocking_reads(positional: bool) {
    let mut router = RpcRouter::new();
    let release = Arc::new(Notify::new());
    let gate = Arc::clone(&release);
    router.request(FS_WRITE_BLOCK_METHOD, move |_, _: ()| {
        let gate = Arc::clone(&gate);
        async move {
            gate.notified().await;
            Ok(())
        }
    });
    router.request(FS_OPEN_METHOD, |_, _: WireFsOpenParams| async { Ok(()) });
    router.request(FS_WRITE_FILE_METHOD, |_, _: ()| async { Ok(()) });
    let open = |mode: FsOpenMode| {
        Some(if positional {
            serde_json::json!(["h", "file:///tmp/file", mode, null])
        } else {
            serde_json::json!({"handleId": "h", "path": "file:///tmp/file", "mode": mode})
        })
    };
    let requests = [
        (1, FS_WRITE_BLOCK_METHOD, None),
        (2, FS_OPEN_METHOD, open(FsOpenMode::Replace)),
        (3, FS_WRITE_FILE_METHOD, None),
        (4, FS_OPEN_METHOD, open(FsOpenMode::Read)),
    ];
    assert_write_order(router, release, requests).await;
}

/// A full stdin pipe must hold back later chunks for that process only.
#[tokio::test]
async fn concurrent_dispatch_orders_stdin_writes_per_process() {
    let mut router = RpcRouter::new();
    let release = Arc::new(Notify::new());
    let gate = Arc::clone(&release);
    router.request(EXEC_WRITE_METHOD, move |_, params: WriteParams| {
        let gate = Arc::clone(&gate);
        async move {
            if params.write_id == "first" {
                gate.notified().await;
            }
            Ok(())
        }
    });
    let requests = [
        (
            1,
            serde_json::json!({"processId": "a", "chunk": "YQ==", "writeId": "first"}),
        ),
        (2, serde_json::json!(["a", "Yg==", "second"])),
        (3, serde_json::json!(["a", "Yw==", "third"])),
        (4, serde_json::json!(["b", "ZA==", "independent"])),
    ]
    .map(|(id, params)| (id, EXEC_WRITE_METHOD, Some(params)));
    assert_write_order(router, release, requests).await;
}

// With two slots, the independent fourth request must pass three ordered writes.
async fn assert_write_order(
    router: RpcRouter<ExecServerHandler>,
    release: Arc<Notify>,
    requests: [(i64, &str, Option<serde_json::Value>); 4],
) {
    let mut fixture = dispatcher_fixture(router, "2".parse().expect("concurrent mode"));
    fixture.dispatcher.initialized = true;
    for (id, method, params) in requests {
        let request = JSONRPCRequest {
            id: RequestId::Integer(id),
            method: method.to_string(),
            params,
            trace: None,
        };
        fixture
            .dispatcher
            .dispatch_request(request, tracing::Span::none(), Instant::now())
            .await;
    }

    for id in [4, 1, 2, 3] {
        let response = timeout(Duration::from_secs(1), fixture.outgoing_rx.recv())
            .await
            .expect("request should make progress");
        assert_eq!(
            response,
            Some(RpcServerOutboundMessage::Response {
                request_id: RequestId::Integer(id),
                result: serde_json::Value::Null,
            })
        );
        if id == 4 {
            release.notify_one();
        }
    }

    while fixture.dispatcher.has_tasks() {
        assert!(matches!(
            fixture.dispatcher.join_next().await,
            RequestTaskResult::Completed
        ));
    }
    let lanes = fixture.dispatcher.lanes.expect("concurrent lanes");
    assert!(lanes.last_write.is_empty());
}

/// A synthetic receipt timestamp makes the pre-dispatch boundary deterministic for every result.
#[tokio::test]
async fn total_duration_preserves_dispatch_duration_and_completion_results() {
    for (method, expected_method, expected_result, close_response) in [
        ("test/success", "test/success", "success", false),
        ("test/error", "test/error", "error", false),
        ("test/unknown", "unknown", "error", false),
        ("test/success", "test/success", "disconnected", true),
        ("test/unknown", "unknown", "disconnected", true),
    ] {
        let mut router = RpcRouter::new();
        router.request(
            "test/success",
            |_handler: Arc<ExecServerHandler>, _params: ()| async {
                Ok::<_, codex_exec_server_protocol::JSONRPCErrorError>(())
            },
        );
        router.request(
            "test/error",
            |_handler: Arc<ExecServerHandler>, _params: ()| async {
                Err::<(), _>(invalid_request("synthetic route error".to_string()))
            },
        );
        let mut fixture = dispatcher_fixture(router, RequestDispatchMode::Inline);
        if close_response {
            fixture.outgoing_rx.close();
        }
        let pre_dispatch_wait = Duration::from_secs(5);
        let received_at = Instant::now() - pre_dispatch_wait;
        let result = fixture
            .dispatcher
            .dispatch_request(
                JSONRPCRequest {
                    id: RequestId::Integer(1),
                    method: method.to_string(),
                    params: None,
                    trace: None,
                },
                tracing::Span::none(),
                received_at,
            )
            .await;
        assert_eq!(
            matches!(result, RequestTaskResult::ConnectionClosed),
            close_response
        );
        let [dispatch_duration, total_duration] =
            assert_request_completion(&fixture.metrics, expected_method, expected_result);
        assert!(total_duration >= dispatch_duration + pre_dispatch_wait);
        fixture.metrics.shutdown().expect("shutdown metrics");
    }
}

/// Disconnecting a running request emits the same result and count for both duration definitions.
#[tokio::test]
async fn total_duration_records_disconnection_during_execution() {
    let execution_started = Arc::new(Notify::new());
    let notify_execution_started = Arc::clone(&execution_started);
    let mut router = RpcRouter::new();
    router.request(
        "test/pending",
        move |_handler: Arc<ExecServerHandler>, _params: ()| {
            let execution_started = Arc::clone(&notify_execution_started);
            async move {
                execution_started.notify_one();
                std::future::pending::<Result<(), codex_exec_server_protocol::JSONRPCErrorError>>()
                    .await
            }
        },
    );
    let mut fixture = dispatcher_fixture(router, RequestDispatchMode::Inline);
    let pre_dispatch_wait = Duration::from_secs(5);
    let received_at = Instant::now() - pre_dispatch_wait;
    let dispatch = fixture.dispatcher.dispatch_request(
        JSONRPCRequest {
            id: RequestId::Integer(1),
            method: "test/pending".to_string(),
            params: None,
            trace: None,
        },
        tracing::Span::none(),
        received_at,
    );
    let disconnect = async {
        execution_started.notified().await;
        fixture
            .disconnected_tx
            .send(/*value*/ true)
            .expect("disconnect request");
    };
    let (result, ()) = timeout(Duration::from_secs(1), async {
        tokio::join!(dispatch, disconnect)
    })
    .await
    .expect("disconnected request should finish");
    assert!(matches!(result, RequestTaskResult::ConnectionClosed));
    let [dispatch_duration, total_duration] =
        assert_request_completion(&fixture.metrics, "test/pending", "disconnected");
    assert!(total_duration >= dispatch_duration + pre_dispatch_wait);
    fixture.metrics.shutdown().expect("shutdown metrics");
}

/// An alias must return fresh policy inputs before the client grants access to the resolved path.
#[cfg(unix)]
#[tokio::test]
async fn checked_read_resolves_alias_before_streaming() -> anyhow::Result<()> {
    let fixture = download_fixture().await;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    std::fs::create_dir(root.join("real"))?;
    std::os::unix::fs::symlink(root.join("real"), root.join("alias"))?;
    std::fs::write(root.join("real/content"), b"x")?;
    let cwd = PathUri::from_host_native_path(&root)?;
    let path = PathUri::from_host_native_path(root.join("alias/content"))?;
    let mut sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::read_only(),
        cwd.clone(),
    );
    sandbox.user_home_dir = crate::server::build_identity::local_environment_info().user_home_dir;
    let (_, route) = fixture
        .dispatcher
        .router
        .request_route("fs/readFile")
        .expect("read route");
    let reply = route(
        Arc::clone(&fixture.dispatcher.handler),
        JSONRPCRequest {
            id: RequestId::Integer(1),
            method: "fs/readFile".into(),
            params: Some(serde_json::json!({
                "path": path, "followSymlinks": false, "sandbox": sandbox, "streamResponse": true,
                "checkConfig": { "cwd": cwd, "configPaths": [["absent_test_setting"]], "requirementsPaths": [] },
            })),
            trace: None,
        },
    ).await;
    assert!(
        fixture.outgoing_rx.is_empty(),
        "no bytes before authorization"
    );
    let Some(RpcServerOutboundMessage::Response { result, .. }) = reply else {
        anyhow::bail!("expected resolved policy inputs");
    };
    assert_eq!(
        result["path"],
        serde_json::json!(PathUri::from_host_native_path(root.join("real/content"))?)
    );
    assert_eq!(result["root"], serde_json::json!(cwd));
    assert!(result["config"]["config"]["layers"].is_array());
    fixture.metrics.shutdown()?;
    Ok(())
}
