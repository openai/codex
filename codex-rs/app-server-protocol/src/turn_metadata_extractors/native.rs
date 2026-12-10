//! Extract native task, automation and environment receipts without tool result bodies.

use super::mcp::text;
use crate::DynamicToolCallOutputContentItem::InputText;
use crate::DynamicToolCallStatus;
use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataRecord;
use crate::ThreadTurnToolCard as Card;
use serde::Deserialize;
use serde_json::Value;

pub(super) fn dynamic(item: ThreadItemPayload) -> Option<ThreadTurnMetadataRecord> {
    let ThreadItemPayload::DynamicToolCall {
        namespace,
        tool,
        arguments,
        status,
        success,
        content_items,
        ..
    } = item
    else {
        return None;
    };
    match (namespace.as_deref(), tool.as_str()) {
        (Some("codex_app"), _) | (None, "request_environment_input" | "finalize_environment") => {}
        _ => return None,
    }
    let texts = content_items
        .iter()
        .flatten()
        .filter_map(|item| match item {
            InputText { text } => Some(text.as_str()),
            _ => None,
        });
    let success = status == DynamicToolCallStatus::Completed && success == Some(true);
    let card = card(&tool, &arguments, texts, success)?;
    Some(ThreadTurnMetadataRecord::ToolCard { card })
}

// Missing fields can default. A present field must have the declared type.
fn optional<'a, T: Deserialize<'a>>(value: Option<&'a Value>) -> Option<Option<T>> {
    value.map(T::deserialize).transpose().ok()
}

pub(super) fn card<'a>(
    tool: &str,
    args: &Value,
    mut texts: impl Iterator<Item = &'a str>,
    success: bool,
) -> Option<Card> {
    match tool {
        "request_environment_input" if success && args["mode"] == "review" => {
            Some(Card::EnvironmentReview)
        }
        "finalize_environment" => Some(Card::EnvironmentSetup {
            name: text(&args["name"])?,
            access: text(&args["access"])?,
            network_enabled: optional(args.get("networkEnabled"))?.unwrap_or(false),
            success,
            repositories: Deserialize::deserialize(&args["repositories"]).ok()?,
            secret_names: Deserialize::deserialize(&args["secretNames"]).ok()?,
            network_domains: optional(args.get("networkDomains"))?,
        }),
        "create_thread" if success => {
            // Desktop reads only the first text block for a created task.
            let result: Value = serde_json::from_str(texts.next()?).ok()?;
            let kind = optional(result.get("kind"))?.unwrap_or("codex");
            let nonblank = |key: &str| {
                result[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let host_id = match kind {
                "codex" if result.get("hostId").is_some() => Some(nonblank("hostId")?),
                "codex" | "chatgpt" => None,
                _ => return None,
            };
            let thread_id = nonblank("threadId");
            let client_thread_id = if thread_id.is_some() {
                None
            } else if kind == "chatgpt" {
                Some(nonblank("clientThreadId")?)
            } else {
                Some(
                    result["clientThreadId"]
                        .as_str()
                        .filter(|id| id.starts_with("client-new-thread:"))?,
                )
            };
            Some(Card::CreatedTask {
                kind: kind.to_owned(),
                thread_id: thread_id.map(str::to_owned),
                client_thread_id: client_thread_id.map(str::to_owned),
                host_id: host_id.map(str::to_owned),
                target: text(&args["target"]["environment"]["type"]),
            })
        }
        "automation_update" if success => {
            // A status sentence can precede the receipt. Leave competing objects to the full reader.
            let mut objects = texts.filter(|s| s.contains('{'));
            let result: Value = match (objects.next(), objects.next()) {
                (None, _) => Value::Null,
                (Some(body), None) => serde_json::from_str(body).ok()?,
                _ => return None,
            };
            let id = args["id"].as_str()?.trim();
            if id.is_empty() || args.as_object()?.len() != 2 {
                return None;
            }
            match args["mode"].as_str()? {
                "view" if result.is_null() => Some(Card::AutomationView {
                    automation_id: id.to_owned(),
                }),
                "delete" if result["mode"] == "delete" => {
                    let automation_id = result["automationId"].as_str()?.trim();
                    let snapshot = &result["snapshot"];
                    if automation_id.is_empty()
                        || !result["deleteStatus"].is_string()
                        || (!snapshot.is_null()
                            && (!snapshot["kind"].is_string()
                                || snapshot["name"].as_str()?.trim().is_empty()
                                || snapshot["rrule"].as_str()?.trim().is_empty()))
                    {
                        return None;
                    }
                    Some(Card::AutomationDelete {
                        automation_id: automation_id.to_owned(),
                        status: Deserialize::deserialize(&result["deleteStatus"]).ok()?,
                        snapshot: Deserialize::deserialize(snapshot).ok()?,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}
