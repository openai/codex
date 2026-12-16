use std::any::TypeId;

use codex_exec_server::ExecServerError;
use pretty_assertions::assert_eq;
use rmcp::transport::DynamicTransportError;
use rmcp::transport::streamable_http_client::AuthRequiredError;
use rmcp::transport::streamable_http_client::StreamableHttpError;

use crate::http_client_adapter::StreamableHttpClientAdapterError;
use crate::rmcp_client::ClientOperationError;

use super::*;

#[test]
fn local_validation_never_retries_or_recovers_a_session() {
    let error = ClientOperationError::Validation(anyhow::anyhow!("invalid edit"));
    assert!(!RmcpClient::is_retryable_tools_list_error(
        "tools/list",
        &error
    ));
    assert!(!RmcpClient::is_session_expired_404(&error));
    let header = StreamableHttpError::Client(StreamableHttpClientAdapterError::Header(
        "protected header".into(),
    ));
    assert!(!RmcpClient::is_retryable_streamable_http_error(&header));
}

#[test]
fn retryable_initialize_error_includes_discovery_and_initialized_notification_context() {
    let contexts = [
        "send discover request",
        "send initialize request",
        "send initialized notification",
        "receive initialize response",
    ];

    assert_eq!(
        contexts.map(|context| {
            RmcpClient::is_retryable_client_initialize_error(&retryable_initialize_error(context))
        }),
        [true, true, true, false],
    );
}

#[test]
fn streamable_http_retry_classifies_transport_and_auth_errors() {
    let errors = [
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpRequest(
            ExecServerError::RequestNotSent("enterprise policy is updating".to_string()),
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpRequest(
            ExecServerError::HttpRequest("error sending request for url".to_string()),
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpRequest(
            ExecServerError::Server {
                code: JSON_RPC_INTERNAL_ERROR_CODE,
                message: "http/request failed: error sending request for url".to_string(),
            },
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpRequest(
            ExecServerError::Protocol(
                "http response stream `http-1` failed: exec-server transport disconnected"
                    .to_string(),
            ),
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpRequest(
            ExecServerError::Protocol(
                "http response stream `http-1` received seq 2, expected 1".to_string(),
            ),
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpStatus {
            status: 502,
            retryable: true,
            retry_after: None,
            body: "upstream failure".to_string(),
        }),
        StreamableHttpError::UnexpectedServerResponse("HTTP 400: bad request".into()),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::Auth(
            codex_api::AuthError::Transient("credential refresh unavailable".to_string()),
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::Auth(
            codex_api::AuthError::Build("invalid authentication".to_string()),
        )),
        StreamableHttpError::Client(StreamableHttpClientAdapterError::Auth(
            codex_api::AuthError::Policy(codex_http_client::NetworkPolicyDenied::Revoked),
        )),
    ];

    assert_eq!(
        errors.map(|error| RmcpClient::is_retryable_streamable_http_error(&error)),
        [
            false, true, true, true, false, true, false, true, false, false
        ],
    );
}

#[test]
fn startup_http_authentication_challenges_require_reauthorization() {
    let transport_error = || {
        DynamicTransportError::from_parts(
            "streamable_http",
            TypeId::of::<()>(),
            Box::new(
                StreamableHttpError::<StreamableHttpClientAdapterError>::AuthRequired(
                    AuthRequiredError::new("Bearer error=\"invalid_token\"".to_string()),
                ),
            ),
        )
    };
    let errors = [
        anyhow::Error::new(rmcp::service::ClientInitializeError::TransportError {
            error: transport_error(),
            context: "send initialize request".into(),
        }),
        anyhow::Error::new(ClientOperationError::from(
            rmcp::service::ServiceError::TransportSend(transport_error()),
        )),
    ];

    for error in errors {
        assert!(crate::startup_error::is_authentication_required_error(
            &error
        ));
    }
}

fn retryable_initialize_error(context: &'static str) -> rmcp::service::ClientInitializeError {
    rmcp::service::ClientInitializeError::TransportError {
        error: DynamicTransportError::from_parts(
            "streamable_http",
            TypeId::of::<()>(),
            Box::new(StreamableHttpError::Client(
                StreamableHttpClientAdapterError::HandshakeHttpRequest(
                    ExecServerError::HttpRequest("error sending request for url".to_string()),
                ),
            )),
        ),
        context: context.into(),
    }
}

#[tokio::test]
async fn discovery_retries_remember_offers_across_transports() -> anyhow::Result<()> {
    use crate::McpProtocolMode;
    use codex_config::types::AuthKeyringBackendKind;
    use codex_config::types::OAuthCredentialsStoreMode;
    use rmcp::model::ClientCapabilities;
    use rmcp::model::Implementation;
    use rmcp::model::InitializeRequestParams;
    use serde_json::Value;
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::Request;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;

    for (offer_status, rejection_status, expected) in [
        (
            None,
            500,
            vec![
                "server/discover",
                "server/discover",
                "server/discover",
                "initialize",
                "notifications/initialized",
            ],
        ),
        (Some(400), 503, vec!["server/discover"; 4]),
        (Some(503), 503, vec!["server/discover"; 3]),
        (Some(429), 422, vec!["server/discover"; 2]),
    ] {
        let server = MockServer::start().await;
        if let Some(status) = offer_status {
            Mock::given(method("POST"))
                .respond_with(move |req: &Request| {
                    let body: Value = req.body_json().expect("discovery request");
                    ResponseTemplate::new(status).set_body_json(json!({
                        "jsonrpc": "2.0", "id": body["id"].to_string(),
                        "error": {"code": -32022, "message": "unsupported version",
                                  "data": {"supported": ["2026-07-28"]}},
                    }))
                })
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("POST")).respond_with(move |req: &Request| {
            let body: Value = req.body_json().expect("handshake request");
            match body["method"].as_str().expect("method") {
                "server/discover" => ResponseTemplate::new(rejection_status).set_body_string("discovery failed"),
                "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": body["id"], "result": {
                        "protocolVersion":"2025-06-18", "capabilities": {}, "serverInfo":{"name":"test", "version":"1"}
                    }
                })),
                "notifications/initialized" => ResponseTemplate::new(202),
                other => panic!("unexpected method: {other}"),
            }
        }).mount(&server).await;
        let client = RmcpClient::new_streamable_http_client_with_protocol_mode(
            "test",
            &server.uri(),
            /*bearer_token*/ None,
            /*http_headers*/ None,
            /*env_http_headers*/ None,
            OAuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::default(),
            codex_exec_server::Environment::default_for_tests().get_http_client(),
            /*auth_provider*/ None,
            McpProtocolMode::V20260728,
        )
        .await?;
        let context = InitializeContext {
            timeout: Some(Duration::from_secs(5)),
            client_info: InitializeRequestParams::new(
                ClientCapabilities::default(),
                Implementation::new("test", "1"),
            ),
            send_elicitation: Arc::new(Box::new(|_, _| panic!("unexpected elicitation"))),
        };
        let transport = RmcpClient::create_pending_transport(&client.transport_recipe).await?;
        let result = client
            .connect_with_retries(
                transport,
                &context,
                InitializeMode::Normal,
                /*retry_delays_ms*/ &[0, 0],
            )
            .await;
        let methods: Vec<_> = server
            .received_requests()
            .await
            .expect("recorded requests")
            .iter()
            .map(|req| req.body_json::<Value>().expect("JSON-RPC request")["method"].clone())
            .collect();
        assert_eq!(methods, expected);
        if offer_status.is_some() {
            let Err(error) = result else {
                panic!("modern negotiation must not downgrade");
            };
            assert!(
                format!("{error:#}").contains("discovery failed"),
                "{error:#}"
            );
            assert_eq!(crate::startup_http_status(&error), Some(rejection_status));
            let retryable = RmcpClient::is_transient_http_initialize_error(&error);
            assert_eq!(retryable, rejection_status == 503);
        } else {
            result?;
        }
    }
    Ok(())
}
