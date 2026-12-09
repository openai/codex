#![cfg(test)]

use crate::turn_metadata_extractors::extract;
use pretty_assertions::assert_eq;
use serde_json::from_value;
use serde_json::json;
use serde_json::to_value;

#[test]
fn collaboration_preserves_receiver_order_and_additional_agent_states() {
    let item = from_value(json!({
        "type": "collabAgentToolCall", "id": "call", "tool": "wait", "status": "completed",
        "senderThreadId": "parent", "prompt": "  ", "receiverThreadIds": ["b", "a"],
        "agentsStates": {"b": {"status": "running"}, "c": {"status": "completed", "message": "private"}}
    })).unwrap();
    assert_eq!(
        to_value(extract(item, /*in_summary*/ false)).unwrap(),
        json!([
            {"type": "agent", "activity": {
                "type": "collaboration", "tool": "wait", "status": "completed",
                "senderThreadId": "parent", "model": null, "assignmentPreview": null
            }},
            {"type": "agent", "activity": {
                "type": "participant", "threadId": "b", "receiverIndex": 0, "status": "running"
            }},
            {"type": "agent", "activity": {
                "type": "participant", "threadId": "a", "receiverIndex": 1, "status": null
            }},
            {"type": "agent", "activity": {
                "type": "participant", "threadId": "c", "receiverIndex": null, "status": "completed"
            }}
        ])
    );
}

#[test]
fn assignment_preview_omits_context_and_truncates_at_a_character_boundary() {
    let prompt = format!(
        "<page-comment-context>\nPrivate context\n</page-comment-context>\n## My request:\n{}😀 more",
        "a".repeat(255)
    );
    let item = from_value(json!({
        "type": "collabAgentToolCall", "id": "call", "tool": "spawnAgent", "status": "completed",
        "senderThreadId": "parent", "receiverThreadIds": ["child"], "agentsStates": {},
        "prompt": prompt, "model": "model", "reasoningEffort": "high"
    }))
    .unwrap();
    let rows = to_value(extract(item, /*in_summary*/ false)).unwrap();
    assert_eq!(
        rows[0]["activity"],
        json!({
            "type": "collaboration", "tool": "spawnAgent", "status": "completed",
            "senderThreadId": "parent", "model": "model", "assignmentPreview": "a".repeat(255)
        })
    );
}

#[test]
fn preview_keeps_the_request_for_desktop_formatting() {
    let request =
        "**Review** the `patch` in [parse_thread_id](https://example.com/file.rs)\n  and check it";
    let prompt = format!("Context\n## My request:\nEarlier\n## My request for Codex:\n{request}");
    assert_eq!(super::preview(&prompt).as_deref(), Some(request));
}

#[test]
fn ambiguous_followup_defers_only_the_assignment_preview() {
    let item = from_value(json!({
        "type": "collabAgentToolCall", "id": "send", "tool": "sendInput", "status": "completed",
        "senderThreadId": "parent", "receiverThreadIds": ["b", "a"],
        "agentsStates": {"b": {"status": "running"}},
        "prompt": format!("[Start](https://example.com/{}) next", "x".repeat(400))
    }))
    .unwrap();
    assert_eq!(
        to_value(extract(item, /*in_summary*/ false)).unwrap(),
        json!([
            {"type": "agent", "activity": {
                "type": "collaboration", "tool": "sendInput", "status": "completed",
                "senderThreadId": "parent", "model": null,
                "assignmentPreview": null, "assignmentPreviewDeferred": true
            }},
            {"type": "agent", "activity": {
                "type": "participant", "threadId": "b", "receiverIndex": 0, "status": "running"
            }},
            {"type": "agent", "activity": {
                "type": "participant", "threadId": "a", "receiverIndex": 1, "status": null
            }}
        ])
    );
}
