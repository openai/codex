//! Read only the IDs and usage fields needed from high-volume rollout records.
//! Unrecognized layouts fall back to the normal rollout decoder after header validation.

use super::Thread;
use super::YEAR;
use chrono::DateTime;
use chrono::Datelike;
use chrono::Local;
use chrono::Utc;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::TokenCountEvent;
use codex_rollout::RolloutItem;
use serde::Deserialize;

#[derive(Deserialize)]
struct Record<T> {
    timestamp: DateTime<Utc>,
    payload: T,
}

#[derive(Deserialize)]
struct Call {
    call_id: String,
}

#[derive(Deserialize)]
struct Completed {
    item: Item,
}

#[derive(Deserialize)]
struct Item {
    r#type: String,
    id: String,
    source: Option<ExecCommandSource>,
}

/// Return None to retry with the full decoder, including for older field orders.
pub(super) fn record(
    thread: &mut Thread,
    line: &str,
    now: DateTime<Utc>,
    reverted: bool,
) -> Option<()> {
    let (prefix, payload) = line.split_once(r#"","payload":{"#)?;
    if prefix.trim_start_matches('{').contains('{') {
        return None;
    }
    let (_, outer) = prefix.rsplit_once(r#""type":""#)?;
    match outer {
        "compacted" | "world_state" | "retained_context" => return Some(()),
        "token_usage_record" if !reverted => return Some(()),
        _ => {}
    }
    let (kind, _) = payload.strip_prefix(r#""type":""#)?.split_once('"')?;
    let (time, id) = match (outer, kind) {
        ("event_msg", "token_count") => {
            let count = serde_json::from_str::<Record<TokenCountEvent>>(line).ok()?;
            let year = count.timestamp.with_timezone(&Local).year();
            if count.timestamp <= now && year <= YEAR {
                thread.record(
                    RolloutItem::EventMsg(EventMsg::TokenCount(count.payload)),
                    count.timestamp,
                    year == YEAR,
                );
            }
            return Some(());
        }
        ("response_item", "function_call" | "custom_tool_call")
        | ("event_msg", "mcp_tool_call_end" | "patch_apply_end") => {
            let call = serde_json::from_str::<Record<Call>>(line).ok()?;
            (call.timestamp, call.payload.call_id)
        }
        ("event_msg", "item_completed") => {
            let completed = serde_json::from_str::<Record<Completed>>(line).ok()?;
            let item = completed.payload.item;
            match item.r#type.as_str() {
                "Reasoning" | "AgentMessage" => return Some(()),
                "CommandExecution" if item.source == Some(ExecCommandSource::UserShell) => {
                    return Some(());
                }
                "CommandExecution" | "FileChange" | "McpToolCall" => (completed.timestamp, item.id),
                _ => return None,
            }
        }
        (
            "response_item",
            "web_search_call" | "tool_search_call" | "local_shell_call" | "image_generation_call",
        )
        | (
            "event_msg",
            "user_message"
            | "task_started"
            | "turn_started"
            | "thread_goal_updated"
            | "sub_agent_activity"
            | "image_generation_end"
            | "web_search_end",
        ) => return None,
        ("response_item" | "event_msg", _) => return Some(()),
        _ => return None,
    };
    if time <= now && time.with_timezone(&Local).year() == YEAR {
        thread.tools.calls.insert(id);
    }
    Some(())
}
