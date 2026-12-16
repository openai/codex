use super::*;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::openai_models::ModelInfo;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;

fn model_info() -> ModelInfo {
    serde_json::from_value(json!({
        "slug": "test-model",
        "display_name": "Test Model",
        "description": null,
        "supported_reasoning_levels": [],
        "shell_type": "shell_command",
        "visibility": "list",
        "supported_in_api": true,
        "priority": 1,
        "availability_nux": null,
        "upgrade": null,
        "model_messages": null,
        "default_reasoning_summary": "auto",
        "support_verbosity": false,
        "default_verbosity": null,
        "apply_patch_tool_type": null,
        "truncation_policy": {
            "mode": "bytes",
            "limit": 10000
        },
        "supports_image_detail_original": true,
        "context_window": null,
        "auto_compact_token_limit": null,
        "effective_context_window_percent": 95,
        "experimental_supported_tools": [],
        "input_modalities": ["text", "image"],
        "supports_search_tool": false
    }))
    .expect("deserialize test model")
}

#[test]
fn explicit_original_is_allowed_when_model_supports_it() {
    let model_info = model_info();

    assert!(can_request_original_image_detail(&model_info));
    assert_eq!(
        normalize_output_image_detail(&model_info, Some(ImageDetail::Original)),
        Some(ImageDetail::Original)
    );
    assert_eq!(
        normalize_output_image_detail(&model_info, /*detail*/ None),
        None
    );
}

#[test]
fn explicit_original_is_dropped_without_model_support() {
    let mut model_info = model_info();
    model_info.supports_image_detail_original = false;
    assert_eq!(
        normalize_output_image_detail(&model_info, Some(ImageDetail::Original)),
        None
    );
}

#[test]
fn explicit_non_original_detail_is_preserved() {
    let model_info = model_info();

    assert_eq!(
        normalize_output_image_detail(&model_info, Some(ImageDetail::Auto)),
        Some(ImageDetail::Auto)
    );
    assert_eq!(
        normalize_output_image_detail(&model_info, Some(ImageDetail::Low)),
        Some(ImageDetail::Low)
    );
    assert_eq!(
        normalize_output_image_detail(&model_info, Some(ImageDetail::High)),
        Some(ImageDetail::High)
    );
}

#[test]
fn sanitize_original_falls_back_to_high_without_support() {
    let mut items = vec![
        FunctionCallOutputContentItem::InputText {
            text: "header".to_string(),
        },
        FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from("data:image/png;base64,AAA"),
            },
            detail: Some(ImageDetail::Original),
        },
        FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from("data:image/png;base64,BBB"),
            },
            detail: Some(ImageDetail::Low),
        },
    ];

    sanitize_original_image_detail(/*can_request_original_image_detail*/ false, &mut items);

    assert_eq!(
        items,
        vec![
            FunctionCallOutputContentItem::InputText {
                text: "header".to_string(),
            },
            FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from("data:image/png;base64,AAA")
                },
                detail: Some(DEFAULT_IMAGE_DETAIL),
            },
            FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from("data:image/png;base64,BBB")
                },
                detail: Some(ImageDetail::Low),
            },
        ]
    );
}
