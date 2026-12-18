//! Follow a refresh grant through persistence using its owning Tokio task.
//! Keep identifiers out of metrics and never record OAuth payloads or endpoint URLs.

use std::time::Duration;
use std::time::Instant;

use http::StatusCode;
use oauth2::HttpResponse;
use oauth2::basic::BasicErrorResponse;
use oauth2::basic::BasicErrorResponseType;
use rmcp::transport::auth::OAuthHttpClientError;
use tokio::task::Id;

use crate::oauth_http_client::OAuthHttpClientAdapterError;

/// Mark host cleanup before the exporter stops. A pending HTTP future may be dropped later.
pub fn trace_mcp_oauth_shutdown(reason: &'static str) {
    tracing::info!(
        target: "codex_otel.mcp_oauth",
        parent: None,
        pid = std::process::id(),
        event.name = "codex.mcp.oauth.shutdown",
        reason,
    );
}

pub(crate) fn event(task: Option<Id>, stage: &'static str) {
    tracing::info!(
        target: "codex_otel.mcp_oauth",
        parent: None,
        pid = std::process::id(),
        event.name = "codex.mcp.oauth.refresh",
        attempt = task.map(tracing::field::display),
        stage,
        trace_id = (stage == "request").then(codex_otel::current_span_trace_id).flatten(),
    );
}

struct RefreshRequest {
    task: Option<Id>,
    started: Instant,
    outcome: &'static str,
}

// The HTTP client already propagates this span's W3C trace ID when tracing is enabled.
#[tracing::instrument(name = "codex.mcp.oauth.refresh", skip_all, parent = None)]
pub(crate) async fn observe(
    request: impl Future<Output = Result<HttpResponse, OAuthHttpClientError>>,
    timeout: Option<Duration>,
) -> Result<HttpResponse, OAuthHttpClientError> {
    let mut refresh = RefreshRequest {
        task: tokio::task::try_id(),
        started: Instant::now(),
        outcome: "request_dropped",
    };
    event(refresh.task, "request");
    let result = request.await;
    refresh.outcome = match &result {
        // The SDK still has to decode and validate the response before the write.
        Ok(response) if response.status() == StatusCode::OK => "response_ok",
        Ok(response) => match serde_json::from_slice::<BasicErrorResponse>(response.body()) {
            Ok(body) if body.error() == &BasicErrorResponseType::InvalidGrant => "invalid_grant",
            _ => "http_error",
        },
        Err(error) => match error.downcast_ref::<OAuthHttpClientAdapterError>() {
            Some(OAuthHttpClientAdapterError::TimedOut) => "timeout",
            // The HTTP transport erases its error type. Report elapsed deadlines
            // separately without guessing from provider or transport error text.
            _ if timeout.is_some_and(|limit| refresh.started.elapsed() >= limit) => {
                "deadline_elapsed"
            }
            _ => "request_error",
        },
    };
    result
}

impl Drop for RefreshRequest {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        event(self.task, self.outcome);
        let _ = codex_otel::record_global_operation(
            "codex.mcp.oauth.refresh_request",
            "codex.mcp.oauth.refresh_request.duration",
            elapsed,
            &[("outcome", self.outcome)],
        );
    }
}
