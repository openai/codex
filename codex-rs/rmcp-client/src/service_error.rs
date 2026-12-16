//! Access structured MCP errors without dropping their original protocol data.

use anyhow::Error;
use codex_exec_server::ExecServerError;
use rmcp::ErrorData;
use rmcp::service::ServiceError;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use std::time::Duration;

use crate::http_client_adapter::StreamableHttpClientAdapterError;
use crate::rmcp_client::ClientOperationError;

// Keep the full payload for structured callers without copying private task
// details into the debug strings written to rollout traces.
pub(crate) struct TaskError(pub(crate) ErrorData);

impl std::fmt::Debug for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.code.0.fmt(f)
    }
}

impl ClientOperationError {
    // Keep signed URLs and challenge details out of traces. Classify retries
    // first because remote errors can use their message to indicate a retry.
    pub(crate) fn redact_task_http_error(mut self) -> Self {
        if let Self::Service(ServiceError::TransportSend(transport)) = &mut self
            && let Some(http_error) = transport.error.downcast_mut()
        {
            match http_error {
                StreamableHttpError::Client(StreamableHttpClientAdapterError::HttpRequest(
                    ExecServerError::HttpRequest(message)
                    | ExecServerError::Server { message, .. }
                    | ExecServerError::Protocol(message),
                )) => *message = "MCP task request failed".to_string(),
                StreamableHttpError::InsufficientScope(challenge) => {
                    challenge.www_authenticate_header =
                        r#"Bearer error="insufficient_scope""#.to_string();
                    challenge.required_scope = None;
                }
                _ => {}
            }
        }
        self
    }
}

/// Returns the server's structured protocol error, including its original data.
pub fn mcp_error(error: &Error) -> Option<&ErrorData> {
    match error.downcast_ref::<ClientOperationError>()? {
        ClientOperationError::Service(ServiceError::McpError(error))
        | ClientOperationError::Task(TaskError(error)) => Some(error),
        _ => None,
    }
}

/// Preserves a request deadline as a typed error for caller-side telemetry.
pub fn request_timeout_error(label: &str, duration: Duration) -> Error {
    ClientOperationError::Timeout {
        label: label.to_string(),
        duration,
    }
    .into()
}

/// Returns a bounded caller-side failure category without parsing error text.
pub fn request_error_code(error: &Error) -> Option<&'static str> {
    let error = error.downcast_ref::<ClientOperationError>()?;
    Some(match error {
        ClientOperationError::Task(_) => "protocol_error",
        ClientOperationError::Validation(_) => "request_validation",
        ClientOperationError::Timeout { .. } => "request_timeout",
        ClientOperationError::Service(error) => match error {
            ServiceError::Timeout { .. } => "request_timeout",
            ServiceError::ResponseTooLarge { .. } => "response_too_large",
            ServiceError::TransportClosed => "transport_closed",
            ServiceError::TransportSend(_) => "transport_error",
            ServiceError::McpError(_) => "protocol_error",
            ServiceError::UnexpectedResponse => "unexpected_response",
            ServiceError::Cancelled { .. } => "cancelled",
            ServiceError::SubscriptionLagged { .. } => "subscription_lagged",
            ServiceError::InputRequiredRoundsExceeded { .. } => "input_required_rounds_exceeded",
            _ => return None,
        },
    })
}

#[cfg(test)]
#[path = "service_error_tests.rs"]
mod tests;
