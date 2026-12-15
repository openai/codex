//! Captures assistant text delivered by messaging tools after input-rewriting hooks.
//! Tracks nested sends through cancellation and captures evidence before post-tool hooks.

use crate::function_tool::FunctionCallError;
use crate::guardian::GUARDIAN_MAX_ROOT_MESSAGE_TOKENS;
use crate::guardian::guardian_truncate_text;
use crate::session::session::Session;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolCallState;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::SendMessageToUserAsyncHandler;
use crate::tools::handlers::request_user_input_spec::MESSAGE_USER_NAMESPACE;
use crate::tools::handlers::request_user_input_spec::SEND_MESSAGE_TO_USER_ASYNC_TOOL_NAME;
use crate::tools::registry::AnyToolResult;
use crate::tools::registry::RegisteredTool;
use codex_guardian_context::ContextBudgeting;
use codex_history::RetainedUserMessage;
use codex_mcp::PreparedMcpCall;
use codex_protocol::mcp::CallToolResult;
use codex_tools::ToolName;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::task::task_tracker::TaskTrackerToken;

impl RegisteredTool {
    pub(super) fn is_builtin_async_send(&self, name: &ToolName) -> bool {
        self.is_trusted
            && name.name == SEND_MESSAGE_TO_USER_ASYNC_TOOL_NAME
            && (name.is_default_namespace()
                || name.namespace.as_deref() == Some(MESSAGE_USER_NAMESPACE))
    }
}

pub(super) fn admit_code_mode_send(
    session: &Session,
    source: &ToolCallSource,
    tool_name: &ToolName,
    registered_tool: Option<&RegisteredTool>,
) -> Result<Option<TaskTrackerToken>, FunctionCallError> {
    // All MCP User Messaging aliases end in `send_message`.
    if !matches!(source, ToolCallSource::CodeMode { .. })
        || !(tool_name.name.ends_with("send_message")
            || registered_tool.is_some_and(|tool| tool.is_builtin_async_send(tool_name)))
    {
        return Ok(None);
    }
    session.track_code_mode_message().map(Some).ok_or_else(|| {
        FunctionCallError::RespondToModel("code mode nested tool call cancelled".to_owned())
    })
}

/// Captures confirmed delivery before any further await, including post-tool hooks.
pub(super) fn capture_delivery(
    registered_tool: &RegisteredTool,
    invocation: &ToolInvocation,
    result: &AnyToolResult,
    call_state: Option<&ToolCallState>,
) {
    if !result.result.success_for_logging() {
        return;
    }
    if registered_tool.is_builtin_async_send(&invocation.tool_name) {
        // The built-in only produces a hook payload when a post-tool hook matches.
        let Ok(message) = SendMessageToUserAsyncHandler::parse_message(&invocation.payload) else {
            return;
        };
        if matches!(invocation.source, ToolCallSource::CodeMode { .. }) {
            // Nested results go back to JavaScript without a tool output in history.
            record_code_mode_delivery(
                &invocation.session,
                &invocation.step_context.turn.sub_id,
                &invocation.call_id,
                message,
            );
        } else {
            record_direct_delivery(invocation, call_state, message);
        }
    } else if let Some(text) = result.delivered_mcp_message() {
        record_direct_delivery(invocation, call_state, text);
    }
}

fn record_direct_delivery(
    invocation: &ToolInvocation,
    call_state: Option<&ToolCallState>,
    text: impl AsRef<str> + Into<String>,
) {
    if let Some(state) = call_state {
        let delivery = match invocation
            .step_context
            .turn
            .config
            .guardian_context_budgeting()
        {
            ContextBudgeting::Fixed => {
                guardian_truncate_text(text.as_ref(), GUARDIAN_MAX_ROOT_MESSAGE_TOKENS).0
            }
            // History can account for the complete record once it has the call's IDs.
            ContextBudgeting::Elastic => text.into(),
        };
        let _ = state.delivered_assistant_message.set(delivery);
    }
}

/// Starts persistence at the successful MCP response boundary, before result callbacks.
pub(crate) fn record_confirmed_code_mode_send(
    session: &Arc<Session>,
    turn_id: &str,
    call_id: &str,
    source: &ToolCallSource,
    prepared_call: &PreparedMcpCall,
    tool_input: &Value,
    result: &CallToolResult,
) {
    if !matches!(source, ToolCallSource::CodeMode { .. })
        || result.is_error == Some(true)
        || !prepared_call.is_host_owned_apps()
        || !matches!(
            prepared_call.tool_info().tool.name.as_ref(),
            "user_message_send_message"
                | "user_messaging_send_message"
                | "user_message.send_message"
                | "user_messaging.send_message"
        )
    {
        return;
    }
    let Some(text) = tool_input.get("text").and_then(Value::as_str) else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    record_code_mode_delivery(session, turn_id, call_id, text.to_owned());
}

fn record_code_mode_delivery(session: &Arc<Session>, turn_id: &str, call_id: &str, text: String) {
    let message = RetainedUserMessage {
        origin: codex_history::UserInputOrigin::User,
        turn_id: turn_id.to_owned(),
        message_id: Some(call_id.to_owned()),
        text,
        complete: true,
        phase: None,
    };
    let _ = session.record_delivered_assistant_message(message);
}

impl AnyToolResult {
    fn delivered_mcp_message(&self) -> Option<&str> {
        let payload = self.post_tool_use_payload.as_ref()?;
        // MCP hook names normalize prefixed/unprefixed and flat/namespaced calls.
        // Both connector spellings also have a form for catalogs without connector metadata.
        if !matches!(
            payload.tool_name.name(),
            "mcp__codex_apps__user_messaging__send_message"
                | "mcp__codex_apps__user_messaging_send_message"
                | "mcp__codex_apps__user_message__send_message"
                | "mcp__codex_apps__user_message_send_message"
        ) {
            return None;
        }
        let text = payload.tool_input.get("text")?.as_str()?;
        if text.trim().is_empty() {
            return None;
        }
        Some(text)
    }
}

#[cfg(test)]
#[path = "user_messaging_tests.rs"]
mod tests;
