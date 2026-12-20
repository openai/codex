#[cfg(test)]
use codex_app_server_protocol::GeneratedImageRef;
use codex_app_server_protocol::McpToolCallResult;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use serde_json::Value as JsonValue;

// Temporary bandaid for remote clients: thread/resume can include large MCP and
// image-generation payloads. Keep this response-only so persisted rollout
// history, model resume history, and other APIs stay unchanged.
const REDACTED_PAYLOAD: &str = "[redacted]";

pub(super) fn should_redact_thread_resume_payloads(client_name: Option<&str>) -> bool {
    client_name.is_some_and(super::is_chatgpt_mobile_client)
}

pub(super) fn redact_thread_resume_payloads(turns: &mut [Turn]) {
    for turn in turns {
        turn.items.retain_mut(retain_redacted_resume_item);
    }
}

pub(super) fn retain_redacted_resume_item(item: &mut ThreadItem) -> bool {
    match &mut item.payload {
        ThreadItemPayload::McpToolCall {
            arguments,
            result,
            error,
            ..
        } => {
            *arguments = JsonValue::String(REDACTED_PAYLOAD.to_string());
            if result.is_some() {
                *result = Some(Box::new(redacted_mcp_tool_call_result()));
            }
            if let Some(error) = error {
                error.message = REDACTED_PAYLOAD.to_string();
            }
            true
        }
        ThreadItemPayload::ImageGeneration(_) => false,
        _ => true,
    }
}

fn redacted_mcp_tool_call_result() -> McpToolCallResult {
    McpToolCallResult {
        content: vec![serde_json::json!({
            "type": "text",
            "text": REDACTED_PAYLOAD,
        })],
        structured_content: None,
        meta: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::ImageGenerationItem;
    use codex_app_server_protocol::McpToolCallAppContext;
    use codex_app_server_protocol::McpToolCallError;
    use codex_app_server_protocol::McpToolCallStatus;
    use codex_app_server_protocol::SessionSource;
    use codex_app_server_protocol::Thread;
    use codex_app_server_protocol::ThreadItem;
    use codex_app_server_protocol::ThreadStatus;
    use codex_app_server_protocol::TurnItemsView;
    use codex_app_server_protocol::TurnStatus;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;
    use std::sync::Arc;

    #[test]
    fn redacts_mcp_success_result_and_removes_image_generation() {
        let mut thread = test_thread(vec![
            ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "agent-1".to_string(),
                text: "kept".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            },
            ThreadItemPayload::McpToolCall {
                id: "mcp-1".to_string(),
                server: "docs".to_string(),
                environment_id: None,
                tool: "lookup".to_string(),
                status: McpToolCallStatus::Completed,
                arguments: serde_json::json!({"secret":"argument"}),
                app_context: Some(McpToolCallAppContext {
                    connector_id: "calendar".to_string(),
                    link_id: Some("link_calendar".to_string()),
                    resource_uri: Some("ui://widget/lookup.html".to_string()),
                    app_name: Some("Calendar".to_string()),
                    action_name: Some("lookup".to_string()),
                }),
                mcp_app_resource_uri: Some("ui://widget/lookup.html".to_string()),
                mcp_app_ui: None,
                plugin_id: Some("sample@test".to_string()),
                read_only_hint: None,
                result: Some(Box::new(McpToolCallResult {
                    content: vec![serde_json::json!({
                        "type": "text",
                        "text": "secret result"
                    })],
                    structured_content: Some(serde_json::json!({"secret":"structured"})),
                    meta: Some(serde_json::json!({"secret":"meta"})),
                })),
                error: None,
                duration_ms: Some(8),
            },
            ThreadItemPayload::ImageGeneration(ImageGenerationItem {
                saved_path_display: None,
                saved_path_uri: None,
                id: "ig-1".to_string(),
                status: "completed".to_string(),
                revised_prompt: Some("revised".to_string()),
                image: GeneratedImageRef::Inline {
                    result: Arc::from("base64-result"),
                },
                transparent_background: None,
                failure: None,
                saved_path: Some(test_path_buf("/tmp/ig-1.png").abs().into()),
                input_images: Vec::new(),
                imagegen_request_id: None,
                generation_id: None,
                image_metadata: Default::default(),
            }),
        ]);
        thread.turns[0].items[1].started_at_ms = Some(123);
        thread.turns[0].items[2].started_at_ms = Some(456);

        redact_thread_resume_payloads(&mut thread.turns);

        assert_eq!(thread.turns[0].items.len(), 2);
        assert_eq!(thread.turns[0].items[1].started_at_ms, Some(123));
        assert_eq!(
            thread.turns[0].items[0].payload,
            ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "agent-1".to_string(),
                text: "kept".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            }
        );
        assert_eq!(
            thread.turns[0].items[1].payload,
            ThreadItemPayload::McpToolCall {
                id: "mcp-1".to_string(),
                server: "docs".to_string(),
                environment_id: None,
                tool: "lookup".to_string(),
                status: McpToolCallStatus::Completed,
                arguments: JsonValue::String(REDACTED_PAYLOAD.to_string()),
                app_context: Some(McpToolCallAppContext {
                    connector_id: "calendar".to_string(),
                    link_id: Some("link_calendar".to_string()),
                    resource_uri: Some("ui://widget/lookup.html".to_string()),
                    app_name: Some("Calendar".to_string()),
                    action_name: Some("lookup".to_string()),
                }),
                mcp_app_resource_uri: Some("ui://widget/lookup.html".to_string()),
                mcp_app_ui: None,
                plugin_id: Some("sample@test".to_string()),
                read_only_hint: None,
                result: Some(Box::new(redacted_mcp_tool_call_result())),
                error: None,
                duration_ms: Some(8),
            }
        );
    }

    #[test]
    fn redacts_mcp_error_message() {
        let mut thread = test_thread(vec![ThreadItemPayload::McpToolCall {
            id: "mcp-1".to_string(),
            server: "docs".to_string(),
            environment_id: None,
            tool: "lookup".to_string(),
            status: McpToolCallStatus::Failed,
            arguments: serde_json::json!({"secret":"argument"}),
            app_context: None,
            mcp_app_resource_uri: None,
            mcp_app_ui: None,
            plugin_id: None,
            read_only_hint: None,
            result: None,
            error: Some(McpToolCallError {
                message: "secret error".to_string(),
            }),
            duration_ms: Some(8),
        }]);

        redact_thread_resume_payloads(&mut thread.turns);

        assert_eq!(
            thread.turns[0].items[0].payload,
            ThreadItemPayload::McpToolCall {
                id: "mcp-1".to_string(),
                server: "docs".to_string(),
                environment_id: None,
                tool: "lookup".to_string(),
                status: McpToolCallStatus::Failed,
                arguments: JsonValue::String(REDACTED_PAYLOAD.to_string()),
                app_context: None,
                mcp_app_resource_uri: None,
                mcp_app_ui: None,
                plugin_id: None,
                read_only_hint: None,
                result: None,
                error: Some(McpToolCallError {
                    message: REDACTED_PAYLOAD.to_string(),
                }),
                duration_ms: Some(8),
            }
        );
    }

    fn test_thread(items: Vec<ThreadItemPayload>) -> Thread {
        Thread {
            originator: None,
            environments: None,
            id: "thread-1".to_string(),
            extra: None,
            session_id: "session-1".to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: "preview".to_string(),
            ephemeral: false,
            section: None,
            section_entered_at: None,
            project_id: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            history_mode: Default::default(),
            model_provider: "mock_provider".to_string(),
            model: None,
            reasoning_effort: None,
            created_at: 0,
            updated_at: 0,
            recency_at: Some(0),
            status: ThreadStatus::Idle,
            path: None,
            cwd: test_path_buf("/tmp").abs().into(),
            cli_version: "0.0.0".to_string(),
            source: SessionSource::Cli,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: None,
            turns: vec![Turn {
                id: "turn-1".to_string(),
                client_turn_id: None,
                root_turn_id: None,
                items: items.into_iter().map(ThreadItem::untimed).collect(),
                items_view: TurnItemsView::Full,
                status: TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            }],
        }
    }
}
