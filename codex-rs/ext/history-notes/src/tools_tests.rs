use codex_core::config::HistoryNotesConfig;
use codex_extension_api::ExtensionData;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolOutput;
use codex_tools::ToolPayload;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;

use super::HistoryNotesToolOutput;
use super::history_notes_tools;
use crate::backend::HttpBackend;
use crate::backend::HttpContext;

#[test]
fn preserves_encrypted_history_output() {
    let response = json!({"encrypted_output": "enc_payload"});
    let result = HistoryNotesToolOutput::new(response)
        .expect("valid output")
        .to_response_item(
            "call-1",
            &ToolPayload::Function {
                arguments: "{}".to_string(),
            },
        );

    let ResponseInputItem::FunctionCallOutput { output, .. } = result else {
        panic!("expected function-call output");
    };
    assert_eq!(
        output.content_items(),
        Some(
            [FunctionCallOutputContentItem::EncryptedContent {
                encrypted_content: "enc_payload".to_string(),
            }]
            .as_slice()
        )
    );
}

#[test]
fn preserves_images_as_separate_output_items_without_logging_bytes() {
    let response = json!({
        "encrypted_output": "enc_payload",
        "content": "private text",
        "images": [
            {"data": "cG5n", "mime_type": "image/png", "detail": "original"},
            {"data": "anBlZw==", "mime_type": "image/jpeg", "detail": "low"},
            {"data": "Z2lm", "mime_type": "image/gif"},
            {"data": "d2VicA==", "mime_type": "image/webp", "detail": null}
        ]
    });
    let output = HistoryNotesToolOutput::new(response).expect("valid image output");
    assert_eq!(
        output.log_output(),
        json!({"encrypted_output": "enc_payload"}).to_string()
    );
    assert_eq!(
        output.post_tool_use_response(
            "call-1",
            &ToolPayload::Function {
                arguments: "{}".to_string()
            }
        ),
        Some(json!({"encrypted_output": "enc_payload"}))
    );
    assert_eq!(
        output.to_response_item(
            "call-1",
            &ToolPayload::Function {
                arguments: "{}".to_string()
            }
        ),
        ResponseInputItem::FunctionCallOutput {
            call_id: "call-1".to_string(),
            output: FunctionCallOutputPayload::from_content_items(vec![
                FunctionCallOutputContentItem::EncryptedContent {
                    encrypted_content: "enc_payload".to_string()
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,cG5n")
                    },
                    detail: Some(ImageDetail::Original)
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/jpeg;base64,anBlZw==")
                    },
                    detail: Some(ImageDetail::Low)
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/gif;base64,Z2lm")
                    },
                    detail: None
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/webp;base64,d2VicA==")
                    },
                    detail: None
                },
            ])
        }
    );
}

#[test]
fn accepts_empty_attachments_and_legacy_plaintext_results() {
    let payload = ToolPayload::Function {
        arguments: "{}".into(),
    };
    for (result, expected) in [
        (
            json!({"encrypted_output": "enc_payload", "images": []}),
            FunctionCallOutputPayload::from_content_items(vec![
                FunctionCallOutputContentItem::EncryptedContent {
                    encrypted_content: "enc_payload".to_string(),
                },
            ]),
        ),
        (
            json!({"text": "legacy result"}),
            FunctionCallOutputPayload::from_text(json!({"text": "legacy result"}).to_string()),
        ),
    ] {
        let output = HistoryNotesToolOutput::new(result).expect("valid output");
        assert_eq!(
            output.code_mode_result(&payload).into_json(),
            serde_json::Value::Null
        );
        assert_eq!(
            output.to_response_item("call-1", &payload),
            ResponseInputItem::FunctionCallOutput {
                call_id: "call-1".to_string(),
                output: expected
            }
        );
    }
}

#[test]
fn code_mode_returns_readable_results_and_attachments_only_to_js() {
    let payload = ToolPayload::Function {
        arguments: "{}".into(),
    };
    let response = json!({
        "content": "snippet",
        "images": [{"data":"cG5n","mime_type":"image/png","detail":"original"}]
    });
    let output = HistoryNotesToolOutput::for_code_mode(response).unwrap();
    assert_eq!(
        output.code_mode_result(&payload).into_json(),
        json!({
            "content": "snippet",
            "attachments": [{"type":"input_image","image_url":"data:image/png;base64,cG5n","detail":"original"}]
        })
    );
    assert_eq!(output.log_output(), "null");
    assert_eq!(
        output.post_tool_use_response("call", &payload),
        Some(serde_json::Value::Null)
    );
    assert_eq!(
        output.to_response_item("call", &payload),
        ResponseInputItem::FunctionCallOutput {
            call_id: "call".into(),
            output: FunctionCallOutputPayload::from_text("[history result]".into()),
        }
    );
    let encrypted = json!({"encrypted_output": "opaque"});
    assert!(HistoryNotesToolOutput::for_code_mode(encrypted).is_err());
}

#[test]
fn rejects_malformed_attachments_instead_of_silently_dropping_them() {
    for images in [
        json!(null),
        json!({}),
        json!([null]),
        json!([{"mime_type": "image/png"}]),
        json!([{"data": "private-image-bytes"}]),
        json!([{"data": "private-image-bytes", "mime_type": "image/png", "detail": "invalid"}]),
    ] {
        let result = HistoryNotesToolOutput::new(
            json!({"encrypted_output": "enc_payload", "images": images}),
        );
        let Err(codex_extension_api::FunctionCallError::RespondToModel(message)) = result else {
            panic!("expected a model-facing image error");
        };
        assert_eq!(message, "History backend returned invalid image content.");
    }
}

#[test]
fn sparse_catalog_messages_preserve_defaults_and_explicit_empty_descriptions() {
    let spec = super::tool_spec::<crate::requests::NotesReadFile, HistoryNotesToolOutput>;
    let mut expected = spec(/*namespace_description*/ None, /*message*/ None);
    let codex_tools::ToolSpec::Namespace(namespace) = &mut expected else {
        panic!("expected namespace");
    };
    namespace.description.clear();
    let codex_tools::ResponsesApiNamespaceTool::Function(tool) = &mut namespace.tools[0] else {
        panic!("expected function");
    };
    tool.description.clear();
    let messages = codex_protocol::openai_models::NotesToolMessages {
        namespace_description: Some("".into()),
        read_file: Some(codex_protocol::openai_models::ToolMessage {
            description: Some("".into()),
            parameters: Some("".into()),
        }),
        ..Default::default()
    };
    assert_eq!(
        spec(
            messages.namespace_description.as_deref(),
            messages.read_file.as_ref()
        ),
        expected
    );
}

#[test]
fn bundled_tool_contracts() {
    let backend = HttpBackend::new(
        create_model_provider(
            ModelProviderInfo::create_openai_provider(/*base_url*/ None),
            /*auth_manager*/ None,
        ),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        Arc::new(HttpContext {
            session_id: "session-123".to_owned(),
            current_agent_name: "/root".to_owned(),
        }),
    );
    let specs: Vec<_> = history_notes_tools(
        &backend,
        HistoryNotesConfig {
            history: true,
            notes: true,
            ..Default::default()
        },
        &ExtensionData::new("step"),
    )
    .iter()
    .map(|tool| tool.spec())
    .collect();
    insta::assert_snapshot!(serde_json::to_string_pretty(&specs).unwrap());
}
