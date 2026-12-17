use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_otel::BlockingHttpService;
use codex_otel::EXEC_SERVER_CLIENT_REQUEST_COUNT_METRIC;
use codex_otel::OtelExporter;
use codex_otel::OtelHttpProtocol;
use codex_otel::OtelProvider;
use codex_otel::OtelSettings;
use codex_otel::Result;
use codex_otel::current_span_w3c_trace_context;
use codex_otel::set_parent_from_w3c_trace_context;
use codex_protocol::protocol::W3cTraceContext;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::Write as _;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tracing_subscriber::layer::SubscriberExt;

const MAX_BODY_PREFIX_CHARS: usize = 2000;
static TRACE_CONTEXT_CONFIG_LOCK: Mutex<()> = Mutex::new(());

#[path = "otel_headers_helper.rs"]
mod otel_headers_helper;

#[path = "otlp_managed_http.rs"]
mod otlp_managed_http;

struct CapturedRequest {
    path: String,
    content_type: Option<String>,
    body: Vec<u8>,
}

fn read_http_request(
    stream: &mut TcpStream,
) -> std::io::Result<(String, HashMap<String, String>, Vec<u8>)> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    read_http_request_body(stream)
}

fn read_http_request_body(
    stream: &mut impl std::io::Read,
) -> std::io::Result<(String, HashMap<String, String>, Vec<u8>)> {
    let deadline = Instant::now() + Duration::from_secs(2);

    let mut read_next = |buf: &mut [u8]| -> std::io::Result<usize> {
        loop {
            match stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::Interrupted =>
                {
                    if Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "timed out waiting for request data",
                        ));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(err),
            }
        }
    };

    let mut buf = Vec::new();
    let mut scratch = [0u8; 8192];
    let header_end = loop {
        let n = read_next(&mut scratch)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF before headers",
            ));
        }
        buf.extend_from_slice(&scratch[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if buf.len() > 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
    };

    let headers_bytes = &buf[..header_end];
    let mut body_bytes = buf[header_end + 4..].to_vec();

    let headers_str = std::str::from_utf8(headers_bytes).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("headers not utf-8: {err}"),
        )
    })?;
    let mut lines = headers_str.split("\r\n");
    let start = lines.next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request line")
    })?;
    let mut parts = start.split_whitespace();
    let _method = parts.next().unwrap_or_default();
    let path = parts
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing path"))?
        .to_string();

    let mut headers = HashMap::new();
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }

    if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        while body_bytes.len() < len {
            let n = read_next(&mut scratch)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF before body complete",
                ));
            }
            body_bytes.extend_from_slice(&scratch[..n]);
            if body_bytes.len() > len + 1024 * 1024 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "body too large",
                ));
            }
        }
        body_bytes.truncate(len);
    }

    Ok((path, headers, body_bytes))
}

fn blocking_service() -> BlockingHttpService<'static> {
    BlockingHttpService {
        environment: "test",
        name: "codex-cli",
        version: env!("CARGO_PKG_VERSION"),
    }
}

fn write_http_response(stream: &mut TcpStream, status: &str) -> std::io::Result<()> {
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

#[test]
fn otlp_http_exports_paired_histograms_with_cumulative_temporality() -> Result<()> {
    // Isolate the environment setting from other tests, including under Bazel/libtest.
    const CHILD_ENV: &str = "CODEX_OTEL_TEMPORALITY_TEST_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        let current_thread = thread::current();
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                current_thread.name().expect("test name"),
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(
                "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
                "cumulative",
            )
            .env("OTEL_METRIC_EXPORT_INTERVAL", "60000")
            .env(
                "OTEL_RESOURCE_ATTRIBUTES",
                "deployment.team.name=detected,test.detected=retained,service.name=spoofed-service",
            )
            .output()
            .expect("run test with cumulative temporality configured");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    listener.set_nonblocking(true).expect("set_nonblocking");

    let server = thread::spawn(move || {
        let mut batches = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(err) => panic!("accept OTLP request: {err}"),
            };
            let (path, headers, body) = read_http_request(&mut stream).expect("metrics request");
            assert_eq!(path, "/v1/metrics");
            assert!(headers["content-type"].starts_with("application/json"));
            let payload: serde_json::Value = serde_json::from_slice(&body).expect("OTLP JSON");
            let resource = payload["resourceMetrics"][0]["resource"]["attributes"]
                .as_array()
                .expect("resource attributes")
                .iter()
                .map(|attribute| {
                    (
                        attribute["key"].as_str().unwrap(),
                        attribute["value"]["stringValue"].as_str().unwrap(),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            assert_eq!(
                resource
                    .iter()
                    .filter(|(key, _)| matches!(
                        **key,
                        "deployment.team.name"
                            | "service.name"
                            | "service.version"
                            | "env"
                            | "test.detected"
                    ))
                    .map(|(key, value)| (*key, *value))
                    .collect::<BTreeMap<_, _>>(),
                BTreeMap::from([
                    ("deployment.team.name", "platform"),
                    ("service.name", "codex-cli"),
                    ("service.version", env!("CARGO_PKG_VERSION")),
                    ("env", "test"),
                    ("test.detected", "retained")
                ])
            );
            let mut batch = BTreeMap::new();
            for metric in payload["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
                .as_array()
                .expect("metrics")
            {
                let name = metric["name"].as_str().expect("metric name");
                assert!(
                    batch.insert(name.to_owned(), metric.clone()).is_none(),
                    "duplicate {name}"
                );
            }
            // Simulate a collector that rejects any batch containing exponential histograms.
            let status = if batch
                .values()
                .any(|m| m["exponentialHistogram"].is_object())
            {
                "400 Bad Request"
            } else {
                "202 Accepted"
            };
            write_http_response(&mut stream, status).expect("respond to exporter");
            batches.push(batch);
        }
        batches
    });

    let provider = OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        environment: "test".to_string(),
        service_name: "codex-cli".to_string(),
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        exporter: OtelExporter::None,
        trace_exporter: OtelExporter::None,
        metrics_exporter: OtelExporter::OtlpHttp {
            auth: None,
            endpoint: format!("http://{addr}/v1/metrics"),
            headers: HashMap::new(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        runtime_metrics: false,
        span_attributes: HashMap::new(),
        resource_attributes: HashMap::from([
            ("deployment.team.name".to_string(), "platform".to_string()),
            ("service.name".to_string(), "spoofed".to_string()),
            ("service.version".to_string(), "spoofed".to_string()),
            ("env".to_string(), "spoofed".to_string()),
        ]),
        tracestate: BTreeMap::new(),
    })
    .expect("provider setup")
    .expect("metrics provider");
    assert!(provider.logger.is_none());
    assert!(provider.tracer_provider.is_none());
    let metrics = provider.metrics().expect("metrics client");

    metrics.counter("codex.turns", /*inc*/ 1, &[("source", "test")])?;
    // Custom OTLP must retain names excluded from the built-in Statsig route.
    let counters = [
        "codex.api_request",
        "codex.conversation.turn.count",
        "codex.tool.call",
    ];
    for name in counters {
        metrics.counter(name, /*inc*/ 1, &[])?;
    }
    metrics.counter_with_description(
        EXEC_SERVER_CLIENT_REQUEST_COUNT_METRIC,
        "Client-side exec-server RPC attempts.",
        /*inc*/ 1,
        &[("method", "fs/readFile")],
    )?;
    let durations = [
        "codex.api_request.duration_ms",
        "codex.responses_api_engine_iapi_ttft.duration_ms",
        "codex.responses_api_engine_service_tbt.duration_ms",
        "codex.responses_api_engine_service_ttft.duration_ms",
    ];
    for name in durations {
        metrics.record_duration(name, Duration::from_millis(100), &[])?;
    }
    for ms in [150, 165, 240] {
        metrics.record_duration(
            "codex.tool.call.duration_ms",
            Duration::from_millis(ms),
            &[("tool", "test")],
        )?;
    }
    metrics.record_duration_seconds_with_description(
        "exec_server_request_duration_seconds",
        "Request duration.",
        Duration::from_millis(125),
        &[],
    )?;
    metrics.histogram(
        "codex.turn.token_usage",
        /*value*/ 100,
        &[("token_type", "total")],
    )?;
    metrics.histogram_with_boundaries(
        "codex.payload_bytes",
        /*value*/ 128,
        &[64.0, 256.0, 1024.0],
        &[("source", "test")],
    )?;
    metrics.gauge_with_description(
        "codex.active",
        "Number of active Codex operations.",
        /*value*/ 1,
        &[("component", "test")],
    )?;
    // Rejecting the v2 batch must not turn a successful legacy flush into an error.
    metrics.shutdown()?;

    let batches = server.join().expect("collector");
    // Independent readers can arrive in either order and repeat cumulative data at shutdown.
    let original = batches
        .iter()
        .find(|batch| batch.contains_key("codex.turns"))
        .expect("original batch");
    let v2 = batches
        .iter()
        .find(|batch| batch.contains_key("codex.tool.call.v2.duration_ms"))
        .expect("v2 batch");
    for name in counters
        .into_iter()
        .chain([EXEC_SERVER_CLIENT_REQUEST_COUNT_METRIC])
    {
        assert!(original[name]["sum"].is_object());
    }
    assert_eq!(original["codex.turns"]["sum"]["aggregationTemporality"], 2);
    assert_eq!(
        original["codex.active"]["gauge"]["dataPoints"][0]["attributes"][0],
        serde_json::json!({"key":"component","value":{"stringValue":"test"}})
    );
    for name in durations {
        assert!(original[name]["histogram"].is_object());
    }
    assert_eq!(
        v2.len(),
        original
            .values()
            .filter(|m| m["histogram"].is_object())
            .count()
    );
    assert!(v2.values().all(|m| m["exponentialHistogram"].is_object()));

    fn cumulative_point(histogram: &serde_json::Value) -> &serde_json::Value {
        assert_eq!(histogram["aggregationTemporality"], 2);
        let [point] = histogram["dataPoints"]
            .as_array()
            .expect("histogram points")
            .as_slice()
        else {
            panic!("expected one histogram point");
        };
        point
    }

    for (name, versioned) in [
        ("codex.turn.token_usage", "codex.turn.v2.token_usage"),
        ("codex.payload_bytes", "codex.v2.payload_bytes"),
        (
            "codex.tool.call.duration_ms",
            "codex.tool.call.v2.duration_ms",
        ),
        (
            "exec_server_request_duration_seconds",
            "exec_server_request_v2_duration_seconds",
        ),
    ] {
        let fixed = &original[name];
        let copy = &v2[versioned];
        assert_eq!(copy["unit"], fixed["unit"]);
        assert_eq!(copy["description"], fixed["description"]);
        let original_point = cumulative_point(&fixed["histogram"]);
        let v2_point = cumulative_point(&copy["exponentialHistogram"]);
        for key in ["attributes", "count", "sum"] {
            assert_eq!(v2_point[key], original_point[key], "{name} {key}");
        }
    }
    let payload = &original["codex.payload_bytes"]["histogram"]["dataPoints"][0];
    assert_eq!(
        payload["explicitBounds"],
        serde_json::json!([64.0, 256.0, 1024.0])
    );
    assert_eq!(payload["bucketCounts"], serde_json::json!([0, 1, 0, 0]));
    let populated_buckets = |counts: &serde_json::Value| {
        counts
            .as_array()
            .expect("bucket counts")
            .iter()
            .filter_map(serde_json::Value::as_u64)
            .filter(|&count| count > 0)
            .collect::<Vec<_>>()
    };
    let fixed = &original["codex.tool.call.duration_ms"]["histogram"]["dataPoints"][0];
    let copy = &v2["codex.tool.call.v2.duration_ms"]["exponentialHistogram"]["dataPoints"][0];
    assert_eq!(populated_buckets(&fixed["bucketCounts"]), vec![3]);
    assert_eq!(
        populated_buckets(&copy["positive"]["bucketCounts"]),
        vec![1, 1, 1]
    );

    Ok(())
}

#[test]
fn otlp_http_exporter_sends_logs_to_collector()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    listener.set_nonblocking(true).expect("set_nonblocking");

    let (tx, rx) = mpsc::channel::<Vec<CapturedRequest>>();
    let server = thread::spawn(move || {
        let mut captured = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let result = read_http_request(&mut stream);
                    let _ = write_http_response(&mut stream, "202 Accepted");
                    if let Ok((path, headers, body)) = result {
                        captured.push(CapturedRequest {
                            path,
                            content_type: headers.get("content-type").cloned(),
                            body,
                        });
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        let _ = tx.send(captured);
    });

    let otel = OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        environment: "test".to_string(),
        service_name: "codex-cli".to_string(),
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        exporter: OtelExporter::OtlpHttp {
            auth: None,
            endpoint: format!("http://{addr}/v1/logs"),
            headers: HashMap::new(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        trace_exporter: OtelExporter::None,
        metrics_exporter: OtelExporter::None,
        runtime_metrics: false,
        resource_attributes: HashMap::from([
            ("deployment.team.name".to_string(), "platform".to_string()),
            ("service.name".to_string(), "spoofed".to_string()),
            ("service.version".to_string(), "spoofed".to_string()),
            ("env".to_string(), "spoofed".to_string()),
            ("host.name".to_string(), "spoofed".to_string()),
        ]),
        span_attributes: HashMap::new(),
        tracestate: BTreeMap::new(),
    })?
    .expect("otel provider");
    let logger_layer = otel.logger_layer().expect("logger layer");
    let subscriber = tracing_subscriber::registry().with(logger_layer);

    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        tracing::event!(
            target: "codex_otel.log_only",
            tracing::Level::INFO,
            event.name = "codex.test.log_exported",
            "test OTEL log export"
        );
    });
    otel.shutdown();

    server.join().expect("server join");
    let captured = rx.recv_timeout(Duration::from_secs(1)).expect("captured");

    let request = captured
        .iter()
        .find(|req| req.path == "/v1/logs")
        .expect("/v1/logs request should be captured");
    let content_type = request
        .content_type
        .as_deref()
        .unwrap_or("<missing content-type>");
    assert!(
        content_type.starts_with("application/json"),
        "unexpected content-type: {content_type}"
    );

    let body = String::from_utf8_lossy(&request.body);
    assert!(
        body.contains("codex.test.log_exported"),
        "expected exported log event not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );
    let payload: serde_json::Value = serde_json::from_slice(&request.body)?;
    let resource = payload["resourceLogs"][0]["resource"]["attributes"]
        .as_array()
        .expect("resource attributes")
        .iter()
        .map(|attribute| {
            (
                attribute["key"].as_str().unwrap(),
                attribute["value"]["stringValue"].as_str().unwrap(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        resource
            .iter()
            .filter(|(key, _)| matches!(
                **key,
                "deployment.team.name" | "service.name" | "service.version" | "env"
            ))
            .map(|(key, value)| (*key, *value))
            .collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            ("deployment.team.name", "platform"),
            ("service.name", "codex-cli"),
            ("service.version", env!("CARGO_PKG_VERSION")),
            ("env", "test")
        ])
    );
    assert_ne!(resource.get("host.name"), Some(&"spoofed"));
    Ok(())
}

#[test]
fn otel_provider_rejects_header_unsafe_configured_tracestate() {
    let result = OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        environment: "test".to_string(),
        service_name: "codex-cli".to_string(),
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        exporter: OtelExporter::None,
        trace_exporter: OtelExporter::OtlpHttp {
            auth: None,
            endpoint: "http://127.0.0.1:1/v1/traces".to_string(),
            headers: HashMap::new(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        metrics_exporter: OtelExporter::None,
        runtime_metrics: false,
        resource_attributes: Default::default(),
        span_attributes: HashMap::new(),
        tracestate: BTreeMap::from([(
            "example".to_string(),
            BTreeMap::from([("alpha".to_string(), "one\ntwo".to_string())]),
        )]),
    });

    let err = result
        .err()
        .expect("header-unsafe configured tracestate should be rejected");
    assert!(err.to_string().contains("configured tracestate value"));
}

#[test]
fn otlp_http_exporter_sends_traces_to_collector()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let _trace_context_config_guard = TRACE_CONTEXT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    listener.set_nonblocking(true).expect("set_nonblocking");

    let (tx, rx) = mpsc::channel::<Vec<CapturedRequest>>();
    let server = thread::spawn(move || {
        let mut captured = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let result = read_http_request(&mut stream);
                    let _ = write_http_response(&mut stream, "202 Accepted");
                    if let Ok((path, headers, body)) = result {
                        captured.push(CapturedRequest {
                            path,
                            content_type: headers.get("content-type").cloned(),
                            body,
                        });
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        let _ = tx.send(captured);
    });

    let otel = OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        environment: "test".to_string(),
        service_name: "codex-cli".to_string(),
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        exporter: OtelExporter::None,
        trace_exporter: OtelExporter::OtlpHttp {
            auth: None,
            endpoint: format!("http://{addr}/v1/traces"),
            headers: HashMap::new(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        metrics_exporter: OtelExporter::None,
        runtime_metrics: false,
        span_attributes: HashMap::from([(
            "test.configured_attribute".to_string(),
            "configured-value".to_string(),
        )]),
        resource_attributes: HashMap::from([
            ("deployment.team.name".to_string(), "platform".to_string()),
            ("service.name".to_string(), "spoofed".to_string()),
            ("service.version".to_string(), "spoofed".to_string()),
            ("env".to_string(), "spoofed".to_string()),
            ("host.name".to_string(), "spoofed".to_string()),
        ]),
        tracestate: BTreeMap::from([(
            "example".to_string(),
            BTreeMap::from([
                ("alpha".to_string(), "one".to_string()),
                ("beta".to_string(), "two".to_string()),
            ]),
        )]),
    })?
    .expect("otel provider");
    let tracing_layer = otel.tracing_layer().expect("tracing layer");
    let subscriber = tracing_subscriber::registry().with(tracing_layer);

    let propagated_trace = tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(
            "trace-loopback",
            otel.name = "trace-loopback",
            otel.kind = "server",
            rpc.system = "jsonrpc",
            rpc.method = "trace-loopback",
        );
        assert!(set_parent_from_w3c_trace_context(
            &span,
            &W3cTraceContext {
                traceparent: Some(
                    "00-00000000000000000000000000000001-0000000000000002-01".to_string(),
                ),
                tracestate: Some("example=alpha:zero;keep:yes,other=value".to_string()),
            },
        ));
        let _guard = span.enter();
        let propagated_trace =
            current_span_w3c_trace_context().expect("current span should have trace context");
        tracing::event!(
            target: "codex_otel.trace_safe",
            tracing::Level::INFO,
            event.name = "codex.test.trace_event",
            "test OTEL trace event"
        );
        tracing::info!("trace loopback event");
        propagated_trace
    });
    otel.shutdown();

    assert_eq!(
        propagated_trace.tracestate.as_deref(),
        Some("example=alpha:one;keep:yes;beta:two,other=value")
    );

    server.join().expect("server join");
    let captured = rx.recv_timeout(Duration::from_secs(1)).expect("captured");

    let request = captured
        .iter()
        .find(|req| req.path == "/v1/traces")
        .expect("/v1/traces request should be captured");
    let content_type = request
        .content_type
        .as_deref()
        .unwrap_or("<missing content-type>");
    assert!(
        content_type.starts_with("application/json"),
        "unexpected content-type: {content_type}"
    );

    let body = String::from_utf8_lossy(&request.body);
    assert!(
        body.contains("trace-loopback"),
        "expected span name not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );
    let payload: serde_json::Value = serde_json::from_slice(&request.body)?;
    let resource = payload["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .expect("resource attributes")
        .iter()
        .map(|attribute| {
            (
                attribute["key"].as_str().unwrap(),
                attribute["value"]["stringValue"].as_str().unwrap(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        resource
            .iter()
            .filter(|(key, _)| matches!(
                **key,
                "deployment.team.name" | "service.name" | "service.version" | "env"
            ))
            .map(|(key, value)| (*key, *value))
            .collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            ("deployment.team.name", "platform"),
            ("service.name", "codex-cli"),
            ("service.version", env!("CARGO_PKG_VERSION")),
            ("env", "test")
        ])
    );
    assert_ne!(resource.get("host.name"), Some(&"spoofed"));
    assert!(
        body.contains("codex-cli"),
        "expected service name not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );
    assert!(
        body.contains("test.configured_attribute") && body.contains("configured-value"),
        "expected configured span attribute not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );
    assert!(
        body.contains("codex.test.trace_event"),
        "expected trace event not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn otlp_http_exporter_sends_traces_to_collector_with_bounded_shutdown_in_tokio_runtime()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let _trace_context_config_guard = TRACE_CONTEXT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    listener.set_nonblocking(true).expect("set_nonblocking");

    let otel = OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        environment: "test".to_string(),
        service_name: "codex-cli".to_string(),
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        exporter: OtelExporter::None,
        trace_exporter: OtelExporter::OtlpHttp {
            auth: None,
            endpoint: format!("http://{addr}/v1/traces"),
            headers: HashMap::new(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        metrics_exporter: OtelExporter::None,
        runtime_metrics: false,
        resource_attributes: Default::default(),
        span_attributes: HashMap::new(),
        tracestate: BTreeMap::new(),
    })?
    .expect("otel provider");
    let (tx, rx) = mpsc::channel::<Vec<CapturedRequest>>();
    let (stop_tx, stop_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut captured = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            match stop_rx.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {}
            }

            match listener.accept() {
                Ok((mut stream, _)) => {
                    let result = read_http_request(&mut stream);
                    let _ = write_http_response(&mut stream, "202 Accepted");
                    if let Ok((path, headers, body)) = result {
                        captured.push(CapturedRequest {
                            path,
                            content_type: headers.get("content-type").cloned(),
                            body,
                        });
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        let _ = tx.send(captured);
    });
    let tracing_layer = otel.tracing_layer().expect("tracing layer");
    let subscriber = tracing_subscriber::registry().with(tracing_layer);

    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(
            "trace-loopback-tokio",
            otel.name = "trace-loopback-tokio",
            otel.kind = "server",
            rpc.system = "jsonrpc",
            rpc.method = "trace-loopback-tokio",
        );
        let _guard = span.enter();
        tracing::info!("trace loopback event from tokio runtime");
    });
    let shutdown_result = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(otel.shutdown_with_timeout(Duration::from_secs(/*secs*/ 2)))
    });

    let _ = stop_tx.send(());
    server.join().expect("server join");
    shutdown_result?;
    let captured = rx.recv_timeout(Duration::from_secs(1)).expect("captured");

    let request = captured
        .iter()
        .find(|req| req.path == "/v1/traces")
        .expect("/v1/traces request should be captured");
    let content_type = request
        .content_type
        .as_deref()
        .unwrap_or("<missing content-type>");
    assert!(
        content_type.starts_with("application/json"),
        "unexpected content-type: {content_type}"
    );

    let body = String::from_utf8_lossy(&request.body);
    assert!(
        body.contains("trace-loopback-tokio"),
        "expected span name not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );
    assert!(
        body.contains("codex-cli"),
        "expected service name not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );

    Ok(())
}

#[test]
fn otlp_http_exporter_times_out_when_collector_stalls_during_bounded_shutdown() {
    let _trace_context_config_guard = TRACE_CONTEXT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let (request_started_tx, request_started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept trace request");
        let (path, _, _) = read_http_request(&mut stream).expect("read trace request");
        request_started_tx.send(path).expect("request started");
        release_rx
            .recv_timeout(Duration::from_secs(/*secs*/ 2))
            .expect("collector released");
        write_http_response(&mut stream, "202 Accepted").expect("write trace response");
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let (result, elapsed) = runtime.block_on(async move {
        let otel = OtelProvider::try_new(&OtelSettings {
            headers_helper: None,
            http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            environment: "test".to_string(),
            service_name: "codex-cli".to_string(),
            service_version: env!("CARGO_PKG_VERSION").to_string(),
            exporter: OtelExporter::None,
            trace_exporter: OtelExporter::OtlpHttp {
                auth: None,
                endpoint: format!("http://{addr}/v1/traces"),
                headers: HashMap::new(),
                protocol: OtelHttpProtocol::Json,
                tls: None,
            },
            metrics_exporter: OtelExporter::None,
            runtime_metrics: false,
            resource_attributes: Default::default(),
            span_attributes: HashMap::new(),
            tracestate: BTreeMap::new(),
        })
        .expect("build otel provider")
        .expect("otel provider");
        let tracing_layer = otel.tracing_layer().expect("tracing layer");
        let subscriber = tracing_subscriber::registry().with(tracing_layer);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("trace-loopback-stalled");
            let _guard = span.enter();
            tracing::info!("trace loopback event for stalled collector");
        });

        let started = Instant::now();
        let result = otel
            .shutdown_with_timeout(Duration::from_millis(/*millis*/ 50))
            .await;
        (result, started.elapsed())
    });

    let path = request_started_rx
        .recv_timeout(Duration::from_secs(/*secs*/ 1))
        .expect("trace request reached collector");
    release_tx.send(()).expect("release collector");
    server.join().expect("server join");
    runtime.shutdown_timeout(Duration::from_secs(/*secs*/ 1));

    assert_eq!(path, "/v1/traces");
    assert_eq!(
        result.as_ref().map_err(std::io::Error::kind),
        Err(std::io::ErrorKind::TimedOut)
    );
    assert!(
        elapsed < Duration::from_secs(/*secs*/ 1),
        "bounded shutdown blocked for {elapsed:?}"
    );
}

#[test]
fn otlp_http_exporter_sends_traces_to_collector_in_current_thread_tokio_runtime()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let _trace_context_config_guard = TRACE_CONTEXT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    listener.set_nonblocking(true).expect("set_nonblocking");

    let (tx, rx) = mpsc::channel::<Vec<CapturedRequest>>();
    let server = thread::spawn(move || {
        let mut captured = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let result = read_http_request(&mut stream);
                    let _ = write_http_response(&mut stream, "202 Accepted");
                    if let Ok((path, headers, body)) = result {
                        captured.push(CapturedRequest {
                            path,
                            content_type: headers.get("content-type").cloned(),
                            body,
                        });
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }

        let _ = tx.send(captured);
    });

    let (runtime_result_tx, runtime_result_rx) = mpsc::channel::<std::result::Result<(), String>>();
    let runtime_thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");

        let result = runtime.block_on(async move {
            let otel = blocking_service()
                .traces(&format!("http://{addr}/v1/traces"))
                .map_err(|err| err.to_string())?;
            let tracing_layer = otel.tracing_layer().expect("tracing layer");
            let subscriber = tracing_subscriber::registry().with(tracing_layer);

            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!(
                    "trace-loopback-current-thread",
                    otel.name = "trace-loopback-current-thread",
                    otel.kind = "server",
                    rpc.system = "jsonrpc",
                    rpc.method = "trace-loopback-current-thread",
                );
                let _guard = span.enter();
                tracing::info!("trace loopback event from current-thread tokio runtime");
            });
            otel.shutdown();
            Ok::<(), String>(())
        });
        let _ = runtime_result_tx.send(result);
    });

    runtime_result_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("current-thread runtime should complete")
        .map_err(std::io::Error::other)?;
    runtime_thread.join().expect("runtime thread");

    server.join().expect("server join");
    let captured = rx.recv_timeout(Duration::from_secs(1)).expect("captured");

    let request = captured
        .iter()
        .find(|req| req.path == "/v1/traces")
        .expect("/v1/traces request should be captured");
    let content_type = request
        .content_type
        .as_deref()
        .unwrap_or("<missing content-type>");
    assert!(
        content_type.starts_with("application/json"),
        "unexpected content-type: {content_type}"
    );

    let body = String::from_utf8_lossy(&request.body);
    assert!(
        body.contains("trace-loopback-current-thread"),
        "expected span name not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );
    assert!(
        body.contains("codex-cli"),
        "expected service name not found; body prefix: {}",
        body.chars().take(MAX_BODY_PREFIX_CHARS).collect::<String>()
    );

    Ok(())
}

#[path = "gateway_oauth.rs"]
mod gateway_oauth;
