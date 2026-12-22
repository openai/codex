//! Projects a persisted rollout into the history needed for session reconstruction.
//!
//! [`ModelContextScan`] selects a resumable suffix of the log. [`parse_model_context_item`]
//! can omit fields within each record that reconstruction does not use. Read the original
//! records for display, export, or persistence.

use crate::RolloutItem;
use crate::parse_rollout_item;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

/// Whether a reverse model-context scan needs more rollout items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelContextScanProgress {
    /// The reader should provide the next older rollout item.
    Continue,
    /// The scan has collected a safe bounded suffix.
    Complete,
}

/// Finds a bounded suffix for reconstructing the most recent context window.
///
/// A compaction with replacement history and a window number is a complete conversation-history
/// boundary. Records after it provide any companion state that was persisted. Older compactions
/// missing either field require the complete rollout so reconstruction can rebuild their history
/// or window number.
#[derive(Debug, Default)]
pub struct ModelContextScan {
    items_newest_first: Vec<RolloutItem>,
    requires_full_replay: bool,
}

impl ModelContextScan {
    /// Adds the next newest-to-oldest rollout item and reports whether the reader can stop.
    pub fn push(&mut self, item: RolloutItem) -> ModelContextScanProgress {
        let progress = if self.requires_full_replay {
            ModelContextScanProgress::Continue
        } else if let RolloutItem::Compacted(compacted) = &item {
            if compacted.replacement_history.is_some() && compacted.window_number.is_some() {
                ModelContextScanProgress::Complete
            } else {
                // This compaction cannot be reconstructed from a bounded suffix. Do not stop at
                // an older compaction because this newer one still affects the surviving history.
                self.requires_full_replay = true;
                ModelContextScanProgress::Continue
            }
        } else {
            ModelContextScanProgress::Continue
        };
        self.items_newest_first.push(item);
        progress
    }

    /// Returns the collected items in chronological order.
    ///
    /// Call this after the reader reaches the beginning of its source or after [`Self::push`]
    /// returns [`ModelContextScanProgress::Complete`].
    pub fn finish(mut self) -> Vec<RolloutItem> {
        self.items_newest_first.reverse();
        self.items_newest_first
    }
}

/// Parse a rollout item for model context reconstruction.
///
/// Completion events may omit command output, MCP arguments and MCP results.
/// Model-facing tool calls and outputs are preserved in response items.
/// Skipped fields may bypass schema validation. Use [`parse_rollout_item`]
/// to validate or read the full persisted record.
pub fn parse_model_context_item(json: &str) -> serde_json::Result<RolloutItem> {
    let mut item = match project_mcp_completion(json) {
        Some(value) => serde_json::from_value(value)?,
        None => parse_rollout_item(json)?,
    };
    project_for_model_context(&mut item);
    Ok(item)
}

/// Decode the persisted envelope, including image references, even when projecting a tool call.
pub(crate) fn parse_model_context_line(bytes: &[u8]) -> serde_json::Result<RolloutItem> {
    let mut line = match str::from_utf8(bytes).ok().and_then(project_mcp_completion) {
        Some(value) => crate::decode_rollout_line(value)?,
        None => crate::parse_rollout_line_bytes(bytes)?,
    };
    project_for_model_context(&mut line.item);
    Ok(line.item)
}

fn project_for_model_context(item: &mut RolloutItem) {
    let RolloutItem::EventMsg {
        event: EventMsg::ItemCompleted(completed),
        ..
    } = item
    else {
        return;
    };
    match &mut completed.item {
        TurnItem::CommandExecution(cmd) => cmd.aggregated_output = None,
        TurnItem::McpToolCall(call) => {
            call.result = None;
            // Resource origins compare the requested account with the resolved link_id.
            call.arguments = match (
                &call.mcp_app_resource_uri,
                call.arguments.get("link_id").and_then(Value::as_str),
            ) {
                (Some(_), Some(requested)) => json!({"link_id": requested}),
                _ => Value::Null,
            };
        }
        _ => {}
    }
}

// Decode widget arguments to recover the requested account.
fn project_mcp_completion(json: &str) -> Option<Value> {
    if json.len() < 4096
        || !json.contains("\"McpToolCall\"")
        || json.contains("\"mcpAppResourceUri\"")
    {
        return None;
    }

    #[derive(Deserialize)]
    struct Record {
        payload: Event,
        #[serde(flatten)]
        fields: Map<String, Value>,
    }
    #[derive(Deserialize)]
    struct Event {
        item: Call,
        #[serde(flatten)]
        fields: Map<String, Value>,
    }
    #[derive(Deserialize)]
    struct Call {
        #[serde(rename = "arguments")]
        _arguments: IgnoredAny,
        #[serde(rename = "result", default)]
        _result: Option<IgnoredAny>,
        #[serde(flatten)]
        fields: Map<String, Value>,
    }

    let mut record = serde_json::from_str::<Record>(json).ok()?;
    let mut event = record.payload;
    let mut call = event.item.fields;
    if record.fields.get("type")? != "event_msg"
        || event.fields.get("type")? != "item_completed"
        || call.get("type")? != "McpToolCall"
        // Escaped JSON keys can bypass the literal check above.
        || call.contains_key("mcpAppResourceUri")
    {
        return None;
    }
    call.insert("arguments".into(), Value::Null);
    event.fields.insert("item".into(), Value::Object(call));
    record
        .fields
        .insert("payload".into(), Value::Object(event.fields));
    Some(Value::Object(record.fields))
}

#[cfg(test)]
#[path = "model_context_tests.rs"]
mod tests;
