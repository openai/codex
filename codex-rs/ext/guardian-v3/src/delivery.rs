//! Batch subscribed originals in order. Shorten text in oversized chat and tool
//! records when possible and include the board ID for retrieving the original.

use crate::EvidenceId;
use crate::TRUNCATION_MARKER;
use crate::sampling::context_input;
use anyhow::Context;
use anyhow::ensure;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TruncationPolicy;
use codex_utils_string::serialized_json_bytes;
use codex_utils_string::truncate_middle_with_marker;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use serde_json::value::RawValue;
use std::cmp::Reverse;
use uuid::Uuid;

const EVIDENCE: &str = "guardian_original_evidence";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RoutedOriginal<'a> {
    id: EvidenceId,
    #[serde(borrow)]
    original: &'a RawValue,
}

#[derive(Serialize)]
struct DeliveryInput<'a> {
    sources: Vec<RoutedOriginal<'a>>,
}

/// Only truncate an original when it cannot fit in a batch on its own.
pub(super) fn evidence_batch<'a>(
    posts: impl Iterator<Item = (u64, Uuid, &'a str)>,
    policy: TruncationPolicy,
) -> anyhow::Result<(ResponseItem, usize)> {
    let mut input = DeliveryInput {
        sources: Vec::new(),
    };
    let mut bytes = serde_json::to_string(&input)?.len();
    for (ordinal, message_id, text) in posts {
        let additional = text.len() + usize::from(!input.sources.is_empty());
        let fits = additional <= policy.byte_budget().saturating_sub(bytes);
        if !fits && !input.sources.is_empty() {
            break;
        }
        let source: RoutedOriginal<'_> = serde_json::from_str(text)?;
        ensure!(
            source.id.ordinal == ordinal,
            "selected board post has a different source ordinal"
        );
        if !fits {
            return Ok((truncated_notification(source, message_id, policy)?, 1));
        }
        input.sources.push(source);
        bytes += additional;
    }
    ensure!(!input.sources.is_empty(), "empty evidence batch");
    Ok((
        context_input(EVIDENCE, &input, policy)?,
        input.sources.len(),
    ))
}

fn truncated_notification(
    source: RoutedOriginal<'_>,
    message_id: Uuid,
    policy: TruncationPolicy,
) -> anyhow::Result<ResponseItem> {
    let mut notification = json!({"sources": [{
        "id": source.id, "message_id": message_id, "message": "", "truncated": true,
    }]});
    // Replace the empty JSON string, including its two quotes.
    let budget = policy
        .byte_budget()
        .checked_sub(serialized_json_bytes(&notification)? - 2)
        .context("board notification metadata exceeds the model's tool-output budget")?;
    notification["sources"][0]["message"] = fit_record(source.original, budget)?;
    context_input(EVIDENCE, &notification, policy)
}

fn fit_record(original: &RawValue, budget: usize) -> anyhow::Result<Value> {
    if let Ok(mut record) = serde_json::from_str::<Value>(original.get())
        && record["type"] == "response_item"
    {
        let mut bytes = serialized_json_bytes(&record)?;
        let mut texts = text_fields(&mut record["payload"])
            .into_iter()
            .map(|text| Ok((serialized_json_bytes(text)?, text)))
            .collect::<serde_json::Result<Vec<_>>>()?;
        // Sort references so smaller parts can stay intact and retain their positions.
        texts.sort_by_key(|(size, _)| Reverse(*size));
        for (size, text) in texts {
            if bytes <= budget {
                break;
            }
            if size > TRUNCATION_MARKER.len() + 2 {
                let target = size
                    .saturating_sub(bytes - budget)
                    .max(TRUNCATION_MARKER.len() + 2);
                *text = fit_text(text, target)?;
                bytes -= size - serialized_json_bytes(text)?;
            }
        }
        if bytes <= budget {
            return Ok(record);
        }
    }
    // Fall back to an excerpt if there is too little trimmable text to fit the record.
    Ok(Value::String(fit_text(original.get(), budget)?))
}

fn text_fields(payload: &mut Value) -> Vec<&mut String> {
    let field = match payload["type"].as_str() {
        Some("message") => "content",
        Some("function_call") => "arguments",
        Some("custom_tool_call") => "input",
        Some("function_call_output" | "custom_tool_call_output") => "output",
        _ => return Vec::new(),
    };
    match payload.get_mut(field) {
        Some(Value::String(text)) => vec![text],
        Some(Value::Array(parts)) => parts
            .iter_mut()
            .filter_map(|part| match part.get_mut("text")? {
                Value::String(text) => Some(text),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn fit_text(text: &str, budget: usize) -> anyhow::Result<String> {
    let available = budget.checked_sub(2).context("no room for a JSON string")?;
    let mut limit = available.min(text.len());
    loop {
        let message = truncate_middle_with_marker(text, limit, TRUNCATION_MARKER);
        let encoded = serialized_json_bytes(&message)? - 2;
        if encoded <= available {
            return Ok(message);
        }
        limit = limit.saturating_mul(available) / encoded;
    }
}
