//! Display-only previews for explicit and legacy delegations.

use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::models::FunctionCallOutputBody;

/// Only delegations supply previews. Older deliveries need a tool-name check.
pub fn delegated_output_preview(output: &FunctionCallOutputItem) -> Option<String> {
    let legacy_delegation = matches!(output.namespace.as_deref(), Some("codex_app" | "codex_tui"))
        && matches!(
            output.name.as_str(),
            "create_thread" | "send_message_to_thread"
        );
    let text = match (&output.output, &output.kind) {
        (FunctionCallOutputBody::Text(text), Some(FunctionCallOutputKind::Delegation)) => {
            text.clone()
        }
        (body, None) if legacy_delegation => body.to_text()?,
        _ => return None,
    };
    let preview = delegation_input(&text).unwrap_or(text);
    (!preview.trim().is_empty()).then_some(preview)
}

/// Decode the task text for display without treating the envelope as proof of who sent it.
pub fn delegation_input(text: &str) -> Option<String> {
    let body = text
        .trim()
        .strip_prefix("<codex_delegation>")?
        .strip_suffix("</codex_delegation>")?
        .trim();
    let (_, fields) = body
        .strip_prefix("<source_thread_id>")?
        .split_once("</source_thread_id>")?;
    // Both indented and compact envelopes place the task after the sender fields.
    let (_, input) = fields.split_once("<input>")?;
    let input = input.strip_suffix("</input>")?;
    Some(
        input
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

#[cfg(test)]
#[path = "delegated_preview_tests.rs"]
mod tests;
