//! Exercise production OTLP exporters against a local TLS receiver and a denied listener.

use codex_http_client::DestinationPolicy;
use codex_http_client::HttpClientFactory;
use codex_http_client::NetworkPolicy;
use codex_http_client::NetworkPolicyController;
use codex_http_client::OutboundProxyPolicy;
use codex_otel::OtelExporter;
use codex_otel::OtelHttpProtocol;
use codex_otel::OtelProvider;
use codex_otel::OtelSettings;
use codex_otel::OtelTlsConfig;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::io;
use std::io::Write as _;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use tracing_subscriber::layer::SubscriberExt;

use super::TRACE_CONTEXT_CONFIG_LOCK;
use super::read_http_request_body;

pub(super) const SIGNALS: [&str; 3] = ["logs", "traces", "metrics"];
const SAMPLE: &str = "codex.test.managed_otlp";

/// Restricted OTLP must deliver each signal through the HTTPS policy client.
/// Unready and stale exporters, denied destinations and redirects, and raw gRPC must fail closed.
#[test]
fn managed_otlp_enforces_destination_policy() -> Result<(), Box<dyn std::error::Error>> {
    let _trace_context_config_guard = TRACE_CONTEXT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let denied = TcpListener::bind(("127.0.0.1", 0))?;
        denied.set_nonblocking(true)?;
        let denied_url = format!("https://localhost:{}", denied.local_addr()?.port());
        let grpc = TcpListener::bind(("127.0.0.1", 0))?;
        grpc.set_nonblocking(true)?;
        let grpc_url = format!("https://{}", grpc.local_addr()?);

        let Collector {
            url: collector,
            ca,
            stop,
            receiver,
        } = start_collector(&denied_url)?;
        let controller = NetworkPolicyController::default();
        let policy = controller.policy();
        let restricted = DestinationPolicy::Restricted {
            allowed_hosts: ["127.0.0.1".to_string()].into(),
        };
        let http_provider = |base: &str, policy| {
            build_provider(
                policy,
                SIGNALS.map(|signal| OtelExporter::OtlpHttp {
                    auth: None,
                    endpoint: format!("{base}/{signal}"),
                    headers: Default::default(),
                    protocol: OtelHttpProtocol::Json,
                    tls: Some(tls_config(&ca)),
                }),
            )
        };

        emit_and_shutdown(http_provider(
            &format!("{collector}/unready"),
            policy.clone(),
        )?)
        .await?;
        // Construct before publication to check readiness at export time.
        let approved = http_provider(&format!("{collector}/approved"), policy.clone())?;
        assert!(controller.publish(policy.revision(), restricted.clone()));
        emit_and_shutdown(approved).await?;
        emit_and_shutdown(http_provider(&denied_url, policy.clone())?).await?;
        emit_and_shutdown(http_provider(
            &format!("{collector}/redirect"),
            policy.clone(),
        )?)
        .await?;

        let stale = http_provider(&format!("{collector}/stale"), policy.clone())?;
        policy.invalidate();
        assert!(controller.publish(policy.revision(), restricted));
        emit_and_shutdown(stale).await?;

        let grpc_exporter = OtelExporter::OtlpGrpc {
            endpoint: grpc_url,
            headers: Default::default(),
            tls: Some(tls_config(&ca)),
        };
        emit_and_shutdown(build_provider(
            policy,
            SIGNALS.map(|_| grpc_exporter.clone()),
        )?)
        .await?;

        drop(stop);
        let mut captured = receiver.join().expect("collector thread")?;
        captured.sort();
        let mut expected = ["/approved", "/redirect"]
            .into_iter()
            .flat_map(|prefix| SIGNALS.map(|signal| format!("{prefix}/{signal}")))
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(
            captured, expected,
            "collector's synthetic OTLP request paths"
        );
        assert_eq!(
            denied
                .accept()
                .expect_err("denied HTTP listener saw a connection")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            grpc.accept()
                .expect_err("raw gRPC listener saw a connection")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    })
}

pub(super) fn build_provider(
    policy: NetworkPolicy,
    [logs, traces, metrics]: [OtelExporter; 3],
) -> Result<OtelProvider, Box<dyn std::error::Error>> {
    Ok(OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
            .with_network_policy(policy),
        environment: "test".to_string(),
        service_name: "managed-otlp-test".to_string(),
        service_version: "test".to_string(),
        exporter: logs,
        trace_exporter: traces,
        metrics_exporter: metrics,
        runtime_metrics: false,
        resource_attributes: Default::default(),
        span_attributes: Default::default(),
        tracestate: Default::default(),
    })?
    .expect("configured OTLP provider"))
}

pub(super) async fn emit_and_shutdown(
    provider: OtelProvider,
) -> Result<(), Box<dyn std::error::Error>> {
    let subscriber = tracing_subscriber::registry()
        .with(provider.logger_layer().expect("logs enabled"))
        .with(provider.tracing_layer().expect("traces enabled"));
    tracing::subscriber::with_default(subscriber, || {
        let _span = tracing::info_span!("managed_otlp_test", otel.name = SAMPLE).entered();
        tracing::event!(target: "codex_otel.log_only", tracing::Level::INFO, event.name = SAMPLE, "synthetic OTLP log");
    });
    provider
        .metrics()
        .expect("metrics enabled")
        .counter(SAMPLE, /*inc*/ 1, &[])?;
    provider
        .shutdown_with_timeout(Duration::from_secs(5))
        .await?;
    Ok(())
}

fn tls_config(dir: &TempDir) -> OtelTlsConfig {
    OtelTlsConfig {
        ca_certificate: Some(
            AbsolutePathBuf::from_absolute_path(dir.path().join("collector.pem"))
                .expect("absolute CA path"),
        ),
        ..Default::default()
    }
}

struct Collector {
    url: String,
    ca: TempDir,
    stop: mpsc::Sender<()>,
    receiver: thread::JoinHandle<io::Result<Vec<String>>>,
}

fn start_collector(denied_url: &str) -> Result<Collector, Box<dyn std::error::Error>> {
    let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])?;
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der())
                .into(),
        )?,
    );
    let ca = tempfile::tempdir()?;
    std::fs::write(ca.path().join("collector.pem"), certificate.cert.pem())?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let url = format!("https://{}", listener.local_addr()?);
    let (stop, stopped) = mpsc::channel::<()>();
    let denied_url = denied_url.to_string();
    let receiver = thread::spawn(move || {
        let mut paths = Vec::new();
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false)?;
                    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
                    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
                    let mut stream = rustls::StreamOwned::new(
                        rustls::ServerConnection::new(Arc::clone(&config))
                            .map_err(io::Error::other)?,
                        socket,
                    );
                    let (path, _, body) = read_http_request_body(&mut stream)?;
                    assert!(
                        String::from_utf8_lossy(&body).contains(SAMPLE),
                        "synthetic OTLP payload missing for {path}"
                    );
                    let response = if let Some(signal) = path.strip_prefix("/redirect/") {
                        format!("307 Temporary Redirect\r\nLocation: {denied_url}/{signal}")
                    } else {
                        "200 OK".to_string()
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {response}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                    stream.flush()?;
                    paths.push(path);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if stopped.recv_timeout(Duration::from_millis(5))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        return Ok(paths);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    });
    Ok(Collector {
        url,
        ca,
        stop,
        receiver,
    })
}
