//! Cover failures that must prevent an authenticated OTLP request from leaving the process.

#![cfg(test)]

use super::*;
use opentelemetry_http::HttpClient as _;
use pretty_assertions::assert_eq;

#[derive(Debug)]
struct NoLogin;

impl GatewayTokenProvider for NoLogin {
    fn access_token<'a>(
        &'a self,
        _rejected: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<String>> + Send + 'a>> {
        Box::pin(async { Err(std::io::Error::other("private session details")) })
    }
}

#[tokio::test]
async fn gateway_export_fails_closed_before_network_io() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1/logs", listener.local_addr().unwrap());
    let factory = codex_http_client::HttpClientFactory::new(
        codex_http_client::OutboundProxyPolicy::ReqwestDefault,
    );
    let client = crate::otlp::build_async_http_client(
        &factory,
        /*tls*/ None,
        opentelemetry_otlp::OTEL_EXPORTER_OTLP_LOGS_TIMEOUT,
        /*headers_helper*/ None,
        Some(Arc::new(GatewayAuth {
            endpoint: endpoint.clone(),
            delivery: GatewayOAuthDelivery::Header {
                name: "X-Gateway-Authorization".into(),
                scheme: "Bearer".into(),
            },
            session: Arc::new(NoLogin),
        })),
        crate::otlp::HttpExporterTransport::Async,
    )
    .unwrap();
    let request = |path: &str| http::Request::post(path).body(Bytes::new()).unwrap();
    let failure = client.send_bytes(request(&endpoint)).await.unwrap_err();
    assert_eq!(
        failure.to_string(),
        "no usable gateway OAuth login for OTLP"
    );
    let failure = client
        .send_bytes(request(&format!("{endpoint}/other")))
        .await
        .unwrap_err();
    assert_eq!(
        failure.to_string(),
        "unexpected gateway OTLP destination or credentials"
    );
    for header in ["authorization", "x-gateway-authorization", "host"] {
        let mut conflict = request(&endpoint);
        conflict
            .headers_mut()
            .insert(header, http::HeaderValue::from_static("other"));
        let failure = client.send_bytes(conflict).await.unwrap_err();
        assert_eq!(
            failure.to_string(),
            "unexpected gateway OTLP destination or credentials"
        );
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
