use std::sync::Arc;

use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::GeneratedImageRef;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_protocol::ThreadId;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ImageGenerationEndEvent;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ThreadHistoryMode;
use pretty_assertions::assert_eq;
use serde_json::json;

use super::PERSISTED_MCP_ARGUMENTS_MAX_BYTES;
use super::persisted_event_msg;

fn image_item(image: GeneratedImageRef) -> ImageGenerationItem {
    ImageGenerationItem {
        saved_path_display: None,
        saved_path_uri: None,
        id: "image-1".to_string(),
        status: "completed".to_string(),
        revised_prompt: Some("paint a blue whale".to_string()),
        image,
        transparent_background: Some(false),
        failure: None,
        saved_path: None,
        input_images: Vec::new(),
        imagegen_request_id: None,
        generation_id: None,
        image_metadata: Default::default(),
    }
}

#[test]
fn legacy_keeps_viewed_image_owner_when_the_transient_event_cannot() {
    let mut image = codex_protocol::items::ImageViewItem {
        id: "view".into(),
        path: serde_json::from_str(r#""file:///work/a.png""#).unwrap(),
        environment_id: None,
    };
    let completed = |item| {
        EventMsg::ItemCompleted(ItemCompletedEvent {
            content_token_count: None,
            thread_id: ThreadId::new(),
            turn_id: "turn".into(),
            item: TurnItem::ImageView(item),
            started_at_ms: None,
            completed_at_ms: 1,
        })
    };
    assert!(
        persisted_event_msg(
            &completed(image.clone()),
            ThreadHistoryMode::Legacy,
            /*metadata*/ None
        )
        .is_none()
    );
    image.environment_id = Some("lab-linux".into());
    let event = completed(image);
    for mode in [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated] {
        let persisted =
            persisted_event_msg(&event, mode, /*metadata*/ None).expect("qualified view");
        assert_eq!(
            serde_json::to_value(persisted).unwrap(),
            serde_json::to_value(&event).unwrap()
        );
    }
}

#[test]
fn paginated_image_generation_preserves_file_reference() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::Extension(ExtensionItem::ImageGeneration(image_item(
            GeneratedImageRef::File {
                file_id: "file-1".to_string(),
            },
        ))),
        started_at_ms: Some(1),
        completed_at_ms: 2,
    });

    let persisted =
        persisted_event_msg(&event, ThreadHistoryMode::Paginated, /*metadata*/ None)
            .expect("expected persisted image-generation item");
    let EventMsg::ItemCompleted(persisted) = persisted.as_ref() else {
        panic!("expected persisted image-generation item");
    };
    let TurnItem::Extension(ExtensionItem::ImageGeneration(image)) = &persisted.item else {
        panic!("expected image-generation extension item");
    };

    assert_eq!(
        image,
        &image_item(GeneratedImageRef::File {
            file_id: "file-1".to_string(),
        })
    );
}

#[test]
fn legacy_image_generation_preserves_file_reference() {
    let event = EventMsg::ImageGenerationEnd(ImageGenerationEndEvent {
        saved_path_uri: None,
        call_id: "image-1".to_string(),
        status: "completed".to_string(),
        revised_prompt: Some("paint a blue whale".to_string()),
        image: GeneratedImageRef::File {
            file_id: "file-1".to_string(),
        },
        transparent_background: Some(false),
        failure: None,
        saved_path: None,
        input_images: Vec::new(),
        generation_id: None,
        image_metadata: Default::default(),
    });

    let persisted = persisted_event_msg(&event, ThreadHistoryMode::Legacy, /*metadata*/ None)
        .expect("expected persisted legacy image-generation event");
    let EventMsg::ImageGenerationEnd(persisted) = persisted.as_ref() else {
        panic!("expected persisted legacy image-generation event");
    };

    assert_eq!(
        persisted.image,
        GeneratedImageRef::File {
            file_id: "file-1".to_string(),
        }
    );
}

#[test]
fn inline_image_generation_result_is_preserved() {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::Extension(ExtensionItem::ImageGeneration(image_item(
            GeneratedImageRef::Inline {
                result: Arc::from("base64-image"),
            },
        ))),
        started_at_ms: Some(1),
        completed_at_ms: 2,
    });

    let persisted =
        persisted_event_msg(&event, ThreadHistoryMode::Paginated, /*metadata*/ None)
            .expect("expected persisted inline image-generation item");
    let EventMsg::ItemCompleted(persisted) = persisted.as_ref() else {
        panic!("expected persisted inline image-generation item");
    };
    let TurnItem::Extension(ExtensionItem::ImageGeneration(image)) = &persisted.item else {
        panic!("expected inline image-generation extension item");
    };

    assert_eq!(
        image,
        &image_item(GeneratedImageRef::Inline {
            result: Arc::from("base64-image"),
        })
    );
}

fn persisted_mcp_call(call: McpToolCallItem) -> McpToolCallItem {
    let event = EventMsg::ItemCompleted(ItemCompletedEvent {
        thread_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        item: TurnItem::McpToolCall(call),
        content_token_count: None,
        started_at_ms: None,
        completed_at_ms: 2,
    });
    let EventMsg::ItemCompleted(ItemCompletedEvent {
        item: TurnItem::McpToolCall(call),
        ..
    }) = persisted_event_msg(&event, ThreadHistoryMode::Paginated, /*metadata*/ None)
        .unwrap()
        .into_owned()
    else {
        panic!("expected MCP completion");
    };
    call
}

#[test]
fn mcp_history_omits_auth_challenges() {
    // If serialized before redaction, the challenge would end up in the truncated text preview.
    let challenge = "Bearer secret".repeat(6_000);
    let mut call: McpToolCallItem = serde_json::from_value(json!({
        "id": "call", "server": "test", "tool": "update", "status": "failed", "arguments": {},
        "result": {"content": [], "isError": true, "_meta": {
            "mcp/www_authenticate": [challenge], "other": "keep"
        }}
    }))
    .unwrap();
    call.duration = Some(std::time::Duration::ZERO);
    let legacy = call.as_legacy_end_event("turn-1".to_string()).unwrap();
    let mut expected = call.clone();
    expected.result.as_mut().unwrap().meta = Some(json!({"other": "keep"}));
    assert_eq!(persisted_mcp_call(call.clone()), expected);
    let EventMsg::McpToolCallEnd(stored) =
        persisted_event_msg(&legacy, ThreadHistoryMode::Legacy, /*metadata*/ None)
            .unwrap()
            .into_owned()
    else {
        panic!("expected legacy MCP completion");
    };
    assert_eq!(stored.result.ok(), expected.result);
    let EventMsg::McpToolCallEnd(live) = legacy else {
        panic!("expected live MCP completion");
    };
    assert_eq!(live.result.ok(), call.result);
}

#[test]
fn paginated_mcp_arguments_use_encoded_bytes_and_preserve_widget_account_checks() {
    let mut call: McpToolCallItem = serde_json::from_value(json!({
        "id": "call", "server": "codex_apps", "tool": "show", "status": "completed",
        "mcpAppResourceUri": "ui://widget", "linkId": "requested", "connectorId": "app",
        "mcpAppUi": {"resourceUri": "ui://widget", "preferredModelDisplayMode": "inline"},
        "arguments": {"link_id": "requested", "q": ""},
        "result": {"content": [{"type": "text", "text": "ok"}]}
    }))
    .unwrap();
    let padding =
        PERSISTED_MCP_ARGUMENTS_MAX_BYTES - serde_json::to_vec(&call.arguments).unwrap().len();
    let query = format!("\n{}", "x".repeat(padding - 2));
    call.arguments["q"] = json!(query);
    assert_eq!(persisted_mcp_call(call.clone()), call);

    call.arguments["q"] = json!(format!("{query}x"));
    let mut expected = call.clone();
    expected.arguments = json!(null);
    assert_eq!(persisted_mcp_call(call.clone()), expected);

    call.link_id = Some("other".to_string());
    let projected = persisted_mcp_call(call.clone());
    call.arguments = json!({"link_id": "requested"});
    call.mcp_app_resource_uri = None;
    call.mcp_app_ui = None;
    assert_eq!(projected, call);
}

#[test]
fn paginated_mcp_caps_arguments_and_results_independently() {
    let call = persisted_mcp_call(
        serde_json::from_value(json!({
            "id": "call", "server": "test", "tool": "update", "status": "completed",
            "arguments": {"rows": ["x".repeat(256 * 1024)]},
            "result": {"content": [{"type": "text", "text": "y".repeat(128 * 1024)}]}
        }))
        .unwrap(),
    );
    assert_eq!(call.arguments, json!(null));
    assert!(
        serde_json::to_vec(call.result.as_ref().unwrap())
            .unwrap()
            .len()
            <= 64 * 1024
    );
    assert_eq!(persisted_mcp_call(call.clone()), call);
}

#[test]
fn paginated_mcp_keeps_links_and_account_mismatches_in_large_calls() {
    let link = json!({"type": "resource_link", "uri": "package://one", "name": "one"});
    let call = persisted_mcp_call(
        serde_json::from_value(json!({
            "id": "call", "server": "codex_apps", "tool": "export", "status": "completed",
            "connectorId": "app", "linkId": "personal",
            "arguments": {"link_id": "work", "q": "x".repeat(256 * 1024)},
            "result": {"content": [{"type": "text", "text": "y".repeat(128 * 1024)}, link]}
        }))
        .unwrap(),
    );
    assert_eq!(call.arguments, json!({"link_id": "work"}));
    let result = call.result.as_ref().unwrap();
    assert!(result.content.contains(&link));
    assert!(serde_json::to_vec(result).unwrap().len() <= 64 * 1024);
    assert_eq!(persisted_mcp_call(call.clone()), call);
}

#[test]
fn paginated_mcp_bounds_errors_without_a_result() {
    let call = persisted_mcp_call(
        serde_json::from_value(json!({
            "id": "call", "server": "test", "tool": "update", "status": "failed",
            "arguments": {}, "error": {"message": format!("head{}tail", "🌊".repeat(20_000))}
        }))
        .unwrap(),
    );
    let message = call.error.unwrap().message;
    assert!(message.len() <= 64 * 1024);
    assert!(message.starts_with("head"));
    assert!(message.contains("truncated for persistence"));
    assert!(message.ends_with("tail"));
}
