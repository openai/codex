//! A streaming cyber error is advisory. Only the matching failed response can
//! authorize recovery or contribute usage, even when the socket is reused.

use super::ResponsesStreamEvent;
use super::resolved_cyber_program;
use crate::error::ApiError;
use codex_protocol::turn_input::CyberAccessProgram;
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;

struct Pending {
    error: ApiError,
    deadline: Instant,
}

#[derive(Default)]
pub(crate) struct CyberRefusal {
    unsafe_to_retry: bool,
    response_id: Option<String>,
    conflicting_ids: bool,
    pending: Option<Box<Pending>>,
}

impl CyberRefusal {
    // Timing frames must not extend the wait for a missing terminal.
    pub(crate) fn poll_timeout(&self, idle_timeout: Duration) -> Duration {
        if let Some(pending) = &self.pending {
            idle_timeout.min(pending.deadline.saturating_duration_since(Instant::now()))
        } else {
            idle_timeout
        }
    }

    pub(crate) fn take_pending(&mut self) -> Option<ApiError> {
        self.pending.take().map(|pending| pending.error)
    }

    /// Observe frames before either transport discards unknown or malformed output.
    pub(crate) fn observe(
        &mut self,
        event: Option<&mut ResponsesStreamEvent>,
    ) -> Result<(), ApiError> {
        // ResponsesAPI can insert transport timing immediately before response.failed
        // on both SSE and WebSockets. No other intervening event is expected.
        if let Some(pending) = &self.pending
            && (Instant::now() >= pending.deadline
                || !matches!(
                    event.as_deref().map(ResponsesStreamEvent::kind),
                    Some("response.failed" | "responsesapi.websocket_timing")
                ))
            && let Some(error) = self.take_pending()
        {
            return Err(error);
        }
        let Some(event) = event else {
            self.unsafe_to_retry = true;
            return Ok(());
        };
        match event.kind.as_str() {
            "response.created" | "response.in_progress" => {
                let Some(response) = &event.response else {
                    self.conflicting_ids = true;
                    return Ok(());
                };
                // Bind the request even after output has made it ineligible. We
                // still need to distinguish its usage from a foreign terminal.
                let id = response
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty());
                self.conflicting_ids |= id.is_none()
                    || event
                        .response_id
                        .as_ref()
                        .is_some_and(|other| other.as_str() != id)
                    || (self.response_id.is_some() && self.response_id.as_deref() != id);
                if self.response_id.is_none() {
                    self.response_id = id.map(str::to_owned);
                }
                self.unsafe_to_retry |= response
                    .get("output")
                    .is_some_and(|output| output.as_array().is_none_or(|items| !items.is_empty()))
                    || resolved_cyber_program(response, event.response_id.as_ref())
                        != Some(CyberAccessProgram::Standard);
            }
            _ if self.unsafe_to_retry => {}
            "error" => {
                self.unsafe_to_retry = event
                    .error
                    .as_ref()
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                    != Some("cyber_policy");
            }
            "response.failed"
            | "response.metadata"
            | "codex.response.metadata"
            | "codex.rate_limits"
            | "responsesapi.websocket_timing" => {}
            _ => self.unsafe_to_retry = true,
        }
        Ok(())
    }

    /// Hold only a hinted advisory. On any conflict preserve the refusal without
    /// its hint. An HTTP stream can omit the advisory ID, but never the final ID.
    pub(crate) fn handle_error(
        &mut self,
        mut error: ApiError,
        advisory: bool,
    ) -> Result<(), ApiError> {
        if let ApiError::CyberPolicy { context, .. } = &mut error
            && !advisory
            && (self.conflicting_ids
                || (self.response_id.is_some() && self.response_id != context.response_id))
        {
            **context = Default::default();
        }
        if let Some(pending) = self.take_pending()
            && !matches!((&pending, &error),
                (ApiError::CyberPolicy { context: first, .. }, ApiError::CyberPolicy { context: last, .. })
                    if last.response_id.is_some() && (first.response_id.is_none() || first.response_id == last.response_id))
        {
            return Err(pending);
        }
        if let ApiError::CyberPolicy { context, .. } = &mut error {
            if advisory && context.fallback.take().is_some() {
                self.pending = Some(Box::new(Pending {
                    error,
                    deadline: Instant::now() + Duration::from_secs(3),
                }));
                return Ok(());
            }
            if self.unsafe_to_retry {
                context.fallback = None;
            }
        }
        Err(error)
    }
}
