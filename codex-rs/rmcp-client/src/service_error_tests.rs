//! Verify caller error classification preserves typed causes through context.

use super::*;
use crate::RmcpClient;
use pretty_assertions::assert_eq;
use rmcp::transport::DynamicTransportError;
use std::any::TypeId;

#[test]
fn task_http_errors_keep_the_transport_category_without_signed_urls() {
    let message = "error sending request for url (https://example.test/mcp?sig=private)";
    for cause in [
        ExecServerError::HttpRequest(message.to_string()),
        ExecServerError::Server {
            code: -32603,
            message: format!("http/request failed: {message}"),
        },
        ExecServerError::Protocol(format!("http response stream `http-1` failed: {message}")),
    ] {
        let transport = DynamicTransportError::from_parts(
            "streamable_http",
            TypeId::of::<()>(),
            Box::new(StreamableHttpError::Client(
                StreamableHttpClientAdapterError::HttpRequest(cause),
            )),
        );
        let error = ClientOperationError::Service(ServiceError::TransportSend(transport));
        assert!(RmcpClient::task_poll_retry_delay(&error, /*attempt*/ 0).is_some());
        let error = Error::from(error.redact_task_http_error());
        assert_eq!(request_error_code(&error), Some("transport_error"));
        assert!(!format!("{error:?}").contains("example.test"));
    }
}

#[test]
fn request_error_codes_preserve_typed_causes_through_context() {
    for (error, expected) in [
        (
            request_timeout_error("tools/call", Duration::from_secs(1)),
            Some("request_timeout"),
        ),
        (
            anyhow::Error::from(ClientOperationError::Service(ServiceError::TransportClosed)),
            Some("transport_closed"),
        ),
        (anyhow::anyhow!("timed out awaiting tools/call"), None),
    ] {
        assert_eq!(
            request_error_code(&error.context("tool call failed")),
            expected
        );
    }
}
