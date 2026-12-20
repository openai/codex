use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::tempdir;

#[test]
fn failed_turn_does_not_overwrite_output_last_message_file() {
    let tempdir = tempdir().expect("create tempdir");
    let output_path = tempdir.path().join("last-message.txt");
    std::fs::write(&output_path, "keep existing contents").expect("seed output file");

    let mut processor = EventProcessorWithJsonOutput::new(Some(output_path.clone()));

    let collected = processor.collect_thread_events(ServerNotification::ItemCompleted(
        codex_app_server_protocol::ItemCompletedNotification::new(
            "thread-1".to_string(),
            "turn-1".to_string(),
            ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "msg-1".to_string(),
                text: "partial answer".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        ),
    ));

    assert_eq!(collected.status, CodexStatus::Running);
    assert_eq!(processor.final_message(), Some("partial answer"));

    let status = processor.process_server_notification(ServerNotification::TurnCompleted(
        codex_app_server_protocol::TurnCompletedNotification {
            thread_id: "thread-1".to_string(),
            turn: codex_app_server_protocol::Turn {
                id: "turn-1".to_string(),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: Vec::new(),
                status: TurnStatus::Failed,
                error: Some(codex_app_server_protocol::TurnError {
                    misalignment: None,
                    message: "turn failed".to_string(),
                    additional_details: None,
                    codex_error_info: None,
                }),
                started_at: None,
                completed_at: Some(0),
                duration_ms: None,
            },
        },
    ));

    assert_eq!(status, CodexStatus::InitiateShutdown);
    assert_eq!(processor.final_message(), None);

    let output = BoundOutput::open(&output_path).expect("bind output");
    EventProcessor::print_final_output(&mut processor, Some(output)).expect("print final output");

    assert_eq!(
        std::fs::read_to_string(&output_path).expect("read output file"),
        "keep existing contents"
    );
}

#[test]
fn runtime_warning_emits_a_non_fatal_error_item() {
    let mut processor = EventProcessorWithJsonOutput::new(/*last_message_path*/ None);

    let collected = processor.collect_thread_events(ServerNotification::Warning(
        codex_app_server_protocol::WarningNotification {
            thread_id: Some("thread-1".to_string()),
            message: "invalid global instructions".to_string(),
        },
    ));

    assert_eq!(
        collected,
        CollectedThreadEvents {
            events: vec![ThreadEvent::ItemCompleted(ItemCompletedEvent {
                item: ExecThreadItem {
                    id: "item_0".to_string(),
                    details: ThreadItemDetails::Error(ErrorItem {
                        message: "invalid global instructions".to_string(),
                        severity: Some(ErrorSeverity::Warning),
                    }),
                },
            })],
            status: CodexStatus::Running,
        }
    );
}

#[test]
fn raw_events_fill_gaps_without_duplicating_typed_items() {
    let mut processor = EventProcessorWithJsonOutput::new(/*last_message_path*/ None);
    let image = json!({"type": "imageView", "id": "view", "path": "image.png"});
    let dynamic = json!({
        "type": "dynamicToolCall", "id": "dyn", "tool": "exec", "arguments": {}, "status": "inProgress",
    });
    let call =
        |id, name| json!({"type": "function_call", "call_id": id, "name": name, "arguments": "{}"});
    let result =
        |id| json!({"type": "function_call_output", "call_id": id, "output": "private result"});
    let message = json!({"type": "agentMessage", "id": "async", "text": "Update"});
    let search = json!({"type": "tool_search_call", "execution": "server", "call_id": null, "arguments": {}});
    let pending_search = json!({"type": "tool_search_call", "execution": "client", "call_id": "shell", "arguments": {}});
    let shell = json!({
        "type": "local_shell_call", "call_id": "shell", "status": "in_progress",
        "action": {"type": "exec", "command": ["echo", "private"]},
    });
    let activity = |id, kind| {
        json!({
            "type": "subAgentActivity", "id": id, "kind": kind,
            "agentThreadId": "child", "agentPath": "/root/child",
        })
    };
    let mut events = Vec::new();
    for (method, item) in [
        ("rawResponseItem/completed", call("view", "view_image")),
        ("item/started", image.clone()),
        ("item/completed", image),
        ("rawResponseItem/completed", result("view")),
        ("rawResponseItem/completed", pending_search),
        ("rawResponseItem/completed", shell),
        ("rawResponseItem/completed", call("z", "first")),
        ("rawResponseItem/completed", search),
        ("rawResponseItem/completed", result("shell")),
        ("rawResponseItem/completed", call("dyn", "exec")),
        ("item/started", dynamic),
        ("rawResponseItem/completed", call("a", "second")),
        ("rawResponseItem/completed", call("msg", "send_message")),
        ("item/completed", activity("msg", "interacted")),
        ("item/completed", activity("done", "completed")),
        (
            "rawResponseItem/completed",
            call("async", "send_message_to_user_async"),
        ),
        ("item/started", message.clone()),
        ("item/completed", message),
        ("rawResponseItem/completed", result("async")),
    ] {
        let notification = serde_json::from_value(json!({
            "method": method,
            "params": {"threadId": "t", "turnId": "u", "item": item, "startedAtMs": 1, "completedAtMs": 2},
        })).unwrap();
        events.extend(processor.collect_thread_events(notification).events);
    }
    let interrupted = serde_json::from_value(json!({
        "method": "turn/completed",
        "params": {"threadId": "t", "turn": {"id": "u", "items": [], "status": "interrupted"}},
    }))
    .unwrap();
    events.extend(processor.collect_thread_events(interrupted).events);
    let item = json!({"id": "item_0", "type": "tool_call", "tool": "view_image"});
    assert_eq!(
        json!(events),
        json!([
            {"type": "item.started", "item": item},
            {"type": "item.completed", "item": item},
            {"type": "item.completed", "item": {"id": "item_1", "type": "tool_call", "tool": "tool_search"}},
            {"type": "item.completed", "item": {"id": "item_2", "type": "tool_call", "tool": "local_shell"}},
            {"type": "item.started", "item": {"id": "item_3", "type": "tool_call", "tool": "exec"}},
            {"type": "item.completed", "item": {"id": "item_4", "type": "sub_agent_activity", "kind": "interacted"}},
            {"type": "item.completed", "item": {"id": "item_5", "type": "sub_agent_activity", "kind": "completed"}},
            {"type": "item.completed", "item": {"id": "item_6", "type": "agent_message", "text": "Update"}},
            {"type": "item.completed", "item": {"id": "item_7", "type": "tool_call", "tool": "send_message_to_user_async"}},
            {"type": "item.started", "item": {"id": "item_8", "type": "tool_call", "tool": "tool_search"}},
            {"type": "item.started", "item": {"id": "item_9", "type": "tool_call", "tool": "first"}},
            {"type": "item.started", "item": {"id": "item_10", "type": "tool_call", "tool": "second"}},
        ])
    );
}

#[test]
fn mcp_tool_call_result_preserves_meta_in_jsonl_event() {
    let mut processor = EventProcessorWithJsonOutput::new(/*last_message_path*/ None);

    let collected = processor.collect_thread_events(ServerNotification::ItemCompleted(
        codex_app_server_protocol::ItemCompletedNotification::new(
            "thread-1".to_string(),
            "turn-1".to_string(),
            ThreadItemPayload::McpToolCall {
                id: "mcp-1".to_string(),
                server: "search service".to_string(),
                environment_id: None,
                tool: "web_run".to_string(),
                status: McpToolCallStatus::Completed,
                arguments: json!({"search_query": [{"q": "OpenAI Codex CLI documentation"}]}),
                app_context: None,
                mcp_app_resource_uri: None,
                mcp_app_ui: None,
                plugin_id: None,
                read_only_hint: None,
                result: Some(Box::new(codex_app_server_protocol::McpToolCallResult {
                    content: vec![json!({"type": "text", "text": "search result"})],
                    structured_content: None,
                    meta: Some(json!({"raw_messages": [{"ref_id": "turn0search0"}]})),
                })),
                error: None,
                duration_ms: Some(42),
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        ),
    ));

    assert_eq!(collected.status, CodexStatus::Running);
    assert_eq!(collected.events.len(), 1);

    let ThreadEvent::ItemCompleted(ItemCompletedEvent { item }) = &collected.events[0] else {
        panic!("expected item.completed event");
    };
    let ThreadItemDetails::McpToolCall(item) = &item.details else {
        panic!("expected MCP tool call item");
    };
    let result = item.result.as_ref().expect("expected MCP tool result");
    assert_eq!(
        result.meta,
        Some(json!({"raw_messages": [{"ref_id": "turn0search0"}]}))
    );

    let serialized = serde_json::to_value(&collected.events[0]).expect("serialize event");
    assert_eq!(
        serialized["item"]["result"]["_meta"],
        json!({"raw_messages": [{"ref_id": "turn0search0"}]})
    );
    assert!(serialized["item"]["result"].get("meta").is_none());
}
