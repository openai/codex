//! Exercise the real SDK workers against a gateway that rejects the saved bearer.
use super::otlp_managed_http::SIGNALS;
use super::otlp_managed_http::build_provider;
use super::otlp_managed_http::emit_and_shutdown;
use super::*;
use codex_http_client::NetworkPolicy;
use codex_model_provider_info::GatewayOAuthDelivery;
use codex_otel::GatewayAuth;
use codex_otel::GatewayTokenProvider;
use pretty_assertions::assert_eq;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

#[derive(Debug)]
struct Session;

impl GatewayTokenProvider for Session {
    fn access_token<'a>(
        &'a self,
        rejected: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<String>> + Send + 'a>> {
        Box::pin(async move {
            match rejected {
                None => Ok("saved".into()),
                Some("saved") => Ok("renewed".into()),
                Some(_) => panic!("a rejected export must only be retried once"),
            }
        })
    }
}

#[test]
fn gateway_oauth_retries_the_same_batch_once_for_each_signal() {
    let _trace_context_config_guard = TRACE_CONTEXT_CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("start the test runtime");
    for name in ["authorization", "x-gateway-authorization"] {
        runtime.block_on(check_gateway_export(name));
    }
}

async fn check_gateway_export(name: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test gateway");
    let address = listener.local_addr().expect("get the gateway address");
    listener
        .set_nonblocking(true)
        .expect("set the accept loop to nonblocking");
    let collector = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut requests = BTreeMap::<String, Vec<_>>::new();
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let (path, headers, body) =
                        read_http_request(&mut stream).expect("read the OTLP batch");
                    let attempts = requests.entry(path).or_default();
                    attempts.push((headers, body));
                    let status = if attempts.len() == 1 {
                        "401 Unauthorized"
                    } else {
                        "200 OK"
                    };
                    write_http_response(&mut stream, status).expect("send the gateway response");
                    if requests.len() == 3 && requests.values().all(|v| v.len() >= 2) {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("collector failed: {error}"),
            }
        }
        requests
    });
    let exporter = |signal| {
        let endpoint = format!("http://{address}/tenant/v1/{signal}");
        OtelExporter::OtlpHttp {
            auth: Some(Arc::new(GatewayAuth {
                endpoint: endpoint.clone(),
                delivery: GatewayOAuthDelivery::Header {
                    name: name.into(),
                    scheme: "Bearer".into(),
                },
                session: Arc::new(Session),
            })),
            endpoint,
            headers: HashMap::from([("x-api-key".into(), "collector-only".into())]),
            protocol: OtelHttpProtocol::Binary,
            tls: None,
        }
    };
    let provider = build_provider(NetworkPolicy::default(), SIGNALS.map(exporter))
        .expect("start the OTLP exporters");
    emit_and_shutdown(provider)
        .await
        .expect("flush all three signals");
    let received = collector.join().expect("join the test gateway");
    assert_eq!(received.len(), 3);
    for signal in SIGNALS {
        let attempts = &received[&format!("/tenant/v1/{signal}")];
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].0[name], "Bearer saved");
        assert_eq!(attempts[1].0[name], "Bearer renewed");
        for (headers, _) in attempts {
            assert_eq!(headers["content-type"], "application/x-protobuf");
            assert!(!headers.contains_key("x-api-key"));
            if name != "authorization" {
                assert!(!headers.contains_key("authorization"));
            }
        }
        assert_eq!(attempts[0].1, attempts[1].1);
        assert!(!attempts[0].1.is_empty());
    }
}
