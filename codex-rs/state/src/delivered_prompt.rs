//! Display text for delegated and scheduled prompts.

use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::models::FunctionCallOutputBody;

/// Extract a thread preview without exposing scheduling metadata.
pub fn delivered_prompt_preview(output: &FunctionCallOutputItem) -> Option<String> {
    if let Some(instructions) = automation_instructions(
        output.kind,
        output.namespace.as_deref(),
        &output.name,
        &output.output,
    ) {
        return Some(instructions.to_owned());
    }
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

/// Return the displayable part of a scheduled prompt. Unknown formats stay
/// hidden because the full output can contain memory paths and run metadata.
pub fn automation_instructions<'a>(
    kind: Option<FunctionCallOutputKind>,
    namespace: Option<&str>,
    name: &str,
    output: &'a FunctionCallOutputBody,
) -> Option<&'a str> {
    let FunctionCallOutputBody::Text(text) = output else {
        return None;
    };
    let is_automation = match kind {
        Some(FunctionCallOutputKind::Automation) => true,
        Some(FunctionCallOutputKind::Delegation | FunctionCallOutputKind::ToolResult) => false,
        // Older senders did not label the output.
        None => matches!(
            (namespace, name),
            (Some("agent"), "automation_run") | (Some("codex_app"), "automation_update")
        ),
    };
    if !is_automation {
        return None;
    }
    let instructions = cron_instructions(text).or_else(|| heartbeat_instructions(text))?;
    (!instructions.trim().is_empty()).then_some(instructions)
}

// Desktop's renderAutomationRun writes four lines of metadata and a blank line.
fn cron_instructions(text: &str) -> Option<&str> {
    let mut lines = text.splitn(6, '\n');
    lines.next()?.strip_prefix("Automation: ")?;
    lines.next()?.strip_prefix("Automation ID: ")?;
    lines.next()?.strip_prefix("Automation memory: ")?;
    lines.next()?.strip_prefix("Last run: ")?;
    if !lines.next()?.trim().is_empty() {
        return None;
    }
    let instructions = lines.next()?;
    // A multiline task name could itself contain a header. Don't display the
    // real memory path if the first header was part of the name.
    if instructions.contains("\nAutomation memory: ") && instructions.contains("\nLast run: ") {
        return None;
    }
    Some(instructions)
}

fn heartbeat_instructions(text: &str) -> Option<&str> {
    let mut fields = text
        .trim()
        .strip_prefix("<heartbeat>")?
        .strip_suffix("</heartbeat>")?
        .trim();
    if let Some(rest) = fields.strip_prefix("<automation_id>") {
        fields = rest.split_once("</automation_id>")?.1.trim_start();
    }
    let (_, body) = fields
        .strip_prefix("<current_time_iso>")?
        .split_once("</current_time_iso>")?;
    let instructions = body
        .trim_start()
        .strip_prefix("<instructions>")?
        .strip_suffix("</instructions>")?;
    // Desktop puts the tags on their own lines. Remove those lines without
    // trimming Markdown indentation from the prompt itself.
    if let Some((opening, rest)) = instructions.split_once('\n')
        && opening.trim().is_empty()
        && let Some((prompt, closing)) = rest.rsplit_once('\n')
        && closing.trim().is_empty()
    {
        return Some(prompt.strip_suffix('\r').unwrap_or(prompt));
    }
    Some(instructions)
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
#[path = "delivered_prompt_tests.rs"]
mod tests;
