use base64::Engine;
use codex_api::ImageBackground;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_config::types::ImageGenerationPromptGuidance;
use codex_exec_server::FileSystemEnvironmentAccessor;
use codex_exec_server::LOCAL_FS;
use codex_extension_api::ConversationHistory;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use codex_extension_items::image_generation::ImageGenerationFailure;
use codex_extension_items::image_generation::ImageGenerationInputImage;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::UsageLimitReachedError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolEnvironment;
use codex_tools::ToolExposure;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;

use super::GeneratedImageOutput;
use super::ImageRequest;
use super::ImagegenArgs;
use super::PreparedImageRequest;
use super::imagegen_tool_spec;
use super::request_for_call_args;
use super::save_image_generation_result;
use super::usage_limit_failure;
use crate::IMAGE_GEN_NAMESPACE;
use crate::IMAGEGEN_TOOL_NAME;
use crate::artifact::image_generation_artifact_path;
use crate::artifact::image_generation_output_hint;

const RESULT: &str = "cG5n";

fn unread_history() -> ConversationHistory {
    ConversationHistory::new_deferred(|| panic!("this request should not read history"))
}

#[test]
fn test_usage_limit_failure_without_an_exhausted_window_reset() {
    for (limit_id, expected) in [
        (
            Some("imagegen_premium"),
            Some(ImageGenerationFailure::UsageLimitExceeded {
                limit_id: "imagegen_premium".to_string(),
                resets_at: None,
            }),
        ),
        (Some("premium"), None),
        (None, None),
    ] {
        let error = CodexErr::UsageLimitReached(UsageLimitReachedError {
            plan_type: None,
            resets_at: None,
            limit_window_minutes: None,
            rate_limits: Some(Box::new(
                serde_json::from_value(serde_json::json!({
                    "limit_id": limit_id,
                    "primary": {"used_percent": 100.0},
                    "secondary": {"used_percent": 50.0, "resets_at": 3000}
                }))
                .expect("rate limit snapshot"),
            )),
            promo_message: None,
            rate_limit_reached_type: None,
        });

        assert_eq!(usage_limit_failure(&error), expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn referenced_files_record_the_exact_bytes_read_for_each_request() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = AbsolutePathBuf::from_absolute_path(directory.path()).expect("absolute root");
    let first = root.join("first.png");
    let second = root.join("second.png");
    let access = FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS);
    let environment =
        ToolEnvironment::new("test".to_string(), PathUri::from_abs_path(&root), &access);
    let args = ImagegenArgs {
        gif: None,
        prompt: "combine the references".to_string(),
        transparent_background: false,
        referenced_image_paths: Some(vec![second.clone().into(), first.clone().into()]),
        num_last_images_to_include: None,
    };
    let png = |color| {
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba(color));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("encode PNG");
        bytes.into_inner()
    };
    let second_bytes = png([0, 255, 0, 255]);
    std::fs::write(second.as_path(), &second_bytes).expect("write second image");
    std::fs::write(root.join("unused.png").as_path(), png([0, 0, 255, 255]))
        .expect("write unused image");

    // Reusing a path after replacing its contents must produce a new observation.
    for first_bytes in [png([255, 0, 0, 255]), png([255, 255, 0, 255])] {
        std::fs::write(first.as_path(), &first_bytes).expect("write first image");
        let inputs = [(&second, &second_bytes), (&first, &first_bytes)];
        let expected = PreparedImageRequest {
            request: ImageRequest::Edit(ImageEditRequest {
                output: None,
                images: inputs
                    .iter()
                    .map(|(_, bytes)| ImageReference::Inline {
                        image_url: Arc::from(format!(
                            "data:image/png;base64,{}",
                            base64::engine::general_purpose::STANDARD.encode(bytes)
                        )),
                    })
                    .collect(),
                prompt: args.prompt.clone(),
                background: Some(ImageBackground::Opaque),
                model: "gpt-image-2".to_string(),
                n: None,
                quality: Some(ImageQuality::Auto),
                size: Some("auto".to_string()),
            }),
            input_images: inputs
                .iter()
                .map(|(path, bytes)| ImageGenerationInputImage {
                    path_uri: Some(
                        codex_utils_path_uri::EnvironmentPathUri::new(
                            environment.environment_id.clone(),
                            PathUri::from_abs_path(path),
                        )
                        .expect("valid registered file"),
                    ),
                    path: (*path).clone().into(),
                    sha256: format!("{:x}", Sha256::digest(bytes)),
                })
                .collect(),
        };
        assert_eq!(
            request_for_call_args(&args, unread_history(), std::slice::from_ref(&environment))
                .await
                .expect("edit request"),
            expected
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_or_invalid_reference_does_not_build_an_edit_request() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = AbsolutePathBuf::from_absolute_path(directory.path()).expect("absolute root");
    let invalid = root.join("invalid.png");
    std::fs::write(invalid.as_path(), b"not an image").expect("write invalid image");
    let access = FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS);
    let environment =
        ToolEnvironment::new("test".to_string(), PathUri::from_abs_path(&root), &access);
    for path in [root.join("missing.png"), invalid] {
        let args = ImagegenArgs {
            gif: None,
            prompt: "edit the reference".to_string(),
            transparent_background: false,
            referenced_image_paths: Some(vec![path.into()]),
            num_last_images_to_include: None,
        };
        assert!(
            request_for_call_args(&args, unread_history(), std::slice::from_ref(&environment))
                .await
                .is_err()
        );
    }
}

#[test]
fn artifact_path_sanitizes_session_and_call_ids() {
    let save_root = AbsolutePathBuf::current_dir().expect("current directory should be absolute");

    assert_eq!(
        image_generation_artifact_path(
            &save_root,
            "../session",
            "../call",
            super::GeneratedImageFormat::Png
        ),
        save_root
            .join("generated_images")
            .join("___session")
            .join("___call.png")
    );
}

#[test]
fn uses_reserved_image_gen_namespace() {
    let ToolSpec::Namespace(spec) = imagegen_tool_spec(
        /*gif_enabled*/ false,
        /*per_environment_context*/ false,
        ToolExposure::Direct,
        ImageGenerationPromptGuidance::Control,
    ) else {
        panic!("imagegen should advertise a namespace tool");
    };
    assert_eq!(spec.name, IMAGE_GEN_NAMESPACE);
    let ResponsesApiNamespaceTool::Function(function) = &spec.tools[0] else {
        panic!("imagegen should advertise a function tool");
    };
    assert_eq!(function.name, IMAGEGEN_TOOL_NAME);
}

/// Only the deferred description changes, including for GIF and environment-aware calls.
#[test]
fn guidance_only_changes_the_deferred_description() {
    for gif in [false, true] {
        for environments in [false, true] {
            let spec = |exposure, prompt_guidance| {
                imagegen_tool_spec(gif, environments, exposure, prompt_guidance)
            };
            let control = ImageGenerationPromptGuidance::Control;
            let direct = spec(ToolExposure::Direct, control);
            assert_eq!(spec(ToolExposure::Deferred, control), direct);
            let base = super::IMAGEGEN_DESCRIPTION;
            let gif_suffix = if gif {
                format!("\n{}", super::IMAGEGEN_GIF_DESCRIPTION)
            } else {
                String::new()
            };
            for (variant, guidance) in [
                (
                    ImageGenerationPromptGuidance::Contextual,
                    super::CONTEXTUAL_PROMPT_GUIDANCE,
                ),
                (
                    ImageGenerationPromptGuidance::MinimalRewrite,
                    super::MINIMAL_REWRITE_PROMPT_GUIDANCE,
                ),
            ] {
                assert_eq!(spec(ToolExposure::Direct, variant), direct);
                let deferred = spec(ToolExposure::Deferred, variant);
                let line = format!("- {guidance}\n\n{}", super::REAL_WORLD_DETAILS_GUIDANCE);
                let definitions = codex_tools::collect_code_mode_tool_definitions(
                    [&deferred],
                    Default::default(),
                    Default::default(),
                );
                assert!(definitions[0].description.contains(&line));

                let mut expected = direct.clone();
                let ToolSpec::Namespace(ns) = &mut expected else {
                    panic!("expected an ImageGen namespace");
                };
                let ResponsesApiNamespaceTool::Function(function) = &mut ns.tools[0] else {
                    panic!("expected an ImageGen function");
                };
                assert_eq!(function.description, format!("{base}{gif_suffix}"));
                function.description = format!("{base}{line}\n{gif_suffix}");
                assert_eq!(deferred, expected);
            }
        }
    }
}

#[test]
fn imagegen_code_mode_declaration_describes_generated_image_result() {
    let spec = imagegen_tool_spec(
        /*gif_enabled*/ false,
        /*per_environment_context*/ true,
        ToolExposure::Direct,
        ImageGenerationPromptGuidance::Control,
    );
    let definitions = codex_tools::collect_code_mode_tool_definitions(
        [&spec],
        Default::default(),
        Default::default(),
    );
    let [definition] = definitions.as_slice() else {
        panic!("imagegen should produce one code-mode declaration");
    };
    let (input, return_type) = definition
        .description
        .rsplit_once("): Promise<")
        .expect("imagegen declaration should return a promise");
    assert!(
        input.contains("environment_id?: string") && input.contains("path: string"),
        "{input}"
    );
    assert_eq!(
        return_type,
        "{ image_url: string; output_hint?: string; }>; };\n```"
    );
}

#[test]
fn imagegen_output_schema_does_not_change_direct_api_serialization() {
    let spec = imagegen_tool_spec(
        /*gif_enabled*/ false,
        /*per_environment_context*/ false,
        ToolExposure::Direct,
        ImageGenerationPromptGuidance::Control,
    );
    let mut without_output_schema = spec.clone();
    let ToolSpec::Namespace(namespace) = &mut without_output_schema else {
        panic!("imagegen should advertise a namespace tool");
    };
    let ResponsesApiNamespaceTool::Function(function) = &mut namespace.tools[0] else {
        panic!("imagegen should advertise a function tool");
    };
    function.output_schema = None;

    assert_eq!(
        serde_json::to_value(spec).expect("tool spec should serialize"),
        serde_json::to_value(without_output_schema).expect("tool spec should serialize")
    );
}

#[tokio::test]
async fn omitted_references_generate_with_fixed_defaults() {
    assert_eq!(
        request_for_call_args(
            &ImagegenArgs {
                gif: None,
                prompt: "paint a moonlit lake".to_string(),
                transparent_background: false,
                referenced_image_paths: None,
                num_last_images_to_include: None,
            },
            unread_history(),
            &[],
        )
        .await
        .expect("generation request should build"),
        PreparedImageRequest {
            request: ImageRequest::Generate(ImageGenerationRequest {
                output: None,
                prompt: "paint a moonlit lake".to_string(),
                background: Some(ImageBackground::Opaque),
                model: "gpt-image-2".to_string(),
                n: None,
                quality: Some(ImageQuality::Auto),
                size: Some("auto".to_string()),
            }),
            input_images: Vec::new(),
        }
    );
}

#[tokio::test]
async fn recent_image_fallback_selects_newest_images_in_chronological_order() {
    let history = vec![
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                input_image("user-1"),
                input_image("user-2"),
                ContentItem::InputText {
                    text: "edit these".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCall {
            status: None,
            encrypted_content: None,
            id: None,
            name: "mcp_image".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            call_id: "mcp-call".to_string(),
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some("mcp-call".to_string()),
            name: None,
            namespace: None,
            output: image_output("mcp"),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::CustomToolCall {
            encrypted_content: None,
            id: None,
            status: Some("completed".to_string()),
            call_id: "code-mode-call".to_string(),
            name: "exec".to_string(),
            namespace: None,
            input: String::new(),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::CustomToolCallOutput {
            id: None,
            call_id: "code-mode-call".to_string(),
            name: Some("exec".to_string()),
            output: image_output("code-mode"),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::ImageGenerationCall {
            encrypted_content: None,
            id: Some(ResponseItemId::with_suffix("ig", "generated-call")),
            status: "completed".to_string(),
            revised_prompt: None,
            result: Arc::from("generated"),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCallOutput {
            id: None,
            call_id: None,
            name: Some("notifications".to_string()),
            namespace: Some("slack".to_string()),
            output: image_output("standalone"),
            internal_chat_message_metadata_passthrough: None,
        },
    ];

    assert_eq!(
        request_for_call_args(
            &ImagegenArgs {
                gif: None,
                prompt: "change the lighting".to_string(),
                transparent_background: false,
                referenced_image_paths: None,
                num_last_images_to_include: Some(5),
            },
            ConversationHistory::new(history),
            &[],
        )
        .await
        .expect("history-backed edit request should build"),
        PreparedImageRequest {
            request: ImageRequest::Edit(expected_edit_request(
                "change the lighting",
                &["user-2", "mcp", "code-mode", "generated", "standalone"],
            )),
            input_images: Vec::new(),
        }
    );
}

#[tokio::test]
async fn recent_image_fallback_passes_file_backed_image_to_edit_request() {
    let request = request_for_call_args(
        &ImagegenArgs {
            gif: None,
            prompt: "change the lighting".to_string(),
            transparent_background: false,
            referenced_image_paths: None,
            num_last_images_to_include: Some(1),
        },
        ConversationHistory::new(vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                input_image("older-inline-image"),
                ContentItem::InputImage {
                    image: ImageReference::File {
                        file_id: "newer-file-backed-image".to_string(),
                    },
                    detail: None,
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }]),
        &[],
    )
    .await
    .expect("a selected file-backed image should be passed through");

    assert_eq!(
        request,
        PreparedImageRequest {
            request: ImageRequest::Edit(ImageEditRequest {
                output: None,
                images: vec![ImageReference::File {
                    file_id: "newer-file-backed-image".to_string(),
                }],
                prompt: "change the lighting".to_string(),
                background: Some(ImageBackground::Opaque),
                model: "gpt-image-2".to_string(),
                n: None,
                quality: Some(ImageQuality::Auto),
                size: Some("auto".to_string()),
            }),
            input_images: Vec::new(),
        }
    );
}

/// Tool-output file references must count toward the window instead of exposing an older image.
#[tokio::test]
async fn recent_image_fallback_passes_file_backed_tool_output_to_edit_request() {
    let request = request_for_call_args(
        &ImagegenArgs {
            gif: None,
            prompt: "change the lighting".to_string(),
            transparent_background: false,
            referenced_image_paths: None,
            num_last_images_to_include: Some(1),
        },
        ConversationHistory::new(vec![
            ResponseItem::FunctionCallOutput {
                id: None,
                call_id: Some("older-inline-output".to_string()),
                name: None,
                namespace: None,
                output: image_output("older-inline-image"),
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::CustomToolCallOutput {
                id: None,
                call_id: "newer-file-backed-output".to_string(),
                name: Some("view_image".to_string()),
                output: FunctionCallOutputPayload::from_content_items(vec![
                    FunctionCallOutputContentItem::InputImage {
                        image: ImageReference::File {
                            file_id: "newer-file-backed-image".to_string(),
                        },
                        detail: None,
                    },
                ]),
                internal_chat_message_metadata_passthrough: None,
            },
        ]),
        &[],
    )
    .await
    .expect("a selected file-backed tool output should be passed through");

    assert_eq!(
        request,
        PreparedImageRequest {
            request: ImageRequest::Edit(ImageEditRequest {
                output: None,
                images: vec![ImageReference::File {
                    file_id: "newer-file-backed-image".to_string(),
                }],
                prompt: "change the lighting".to_string(),
                background: Some(ImageBackground::Opaque),
                model: "gpt-image-2".to_string(),
                n: None,
                quality: Some(ImageQuality::Auto),
                size: Some("auto".to_string()),
            }),
            input_images: Vec::new(),
        }
    );
}

#[tokio::test]
async fn conflicting_image_selectors_return_tool_error() {
    let error = request_for_call_args(
        &ImagegenArgs {
            gif: None,
            prompt: "change the lighting".to_string(),
            transparent_background: false,
            referenced_image_paths: Some(vec![
                codex_utils_path_uri::LegacyAppPathString::from_string("/tmp/image.png"),
            ]),
            num_last_images_to_include: Some(1),
        },
        unread_history(),
        &[],
    )
    .await
    .expect_err("conflicting selectors should fail");

    assert_eq!(
        error.to_string(),
        "provide only one of `referenced_image_paths` or `num_last_images_to_include`"
    );
}

#[test]
fn too_many_referenced_image_paths_return_tool_error() {
    let image = serde_json::json!({ "environment_id": "remote", "path": std::env::temp_dir().join("image.png") });
    let arguments =
        serde_json::json!({"prompt": "combine", "referenced_image_paths": vec![image; 6]});
    let error = ImagegenArgs::<super::QualifiedImagePath>::parse(&arguments.to_string())
        .expect_err("too many paths should fail before resolving environments");

    assert_eq!(
        error.to_string(),
        "`referenced_image_paths` must contain at most 5 paths"
    );
}

#[tokio::test]
async fn recent_image_fallback_requires_requested_count() {
    let error = request_for_call_args(
        &ImagegenArgs {
            gif: None,
            prompt: "change the lighting".to_string(),
            transparent_background: false,
            referenced_image_paths: None,
            num_last_images_to_include: Some(2),
        },
        ConversationHistory::new(vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![input_image("only-image")],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }]),
        &[],
    )
    .await
    .expect_err("history-backed edit should require the requested image count");

    assert_eq!(
        error.to_string(),
        "requested the last 2 conversation images, but only 1 were available"
    );
}

#[test]
fn generated_output_returns_image_input_and_output_hint() {
    let output_hint = image_generation_output_hint("/tmp/call-1.png").expect("hint should fit");
    let output = GeneratedImageOutput {
        result: Arc::from(RESULT),
        output_hint: Some(output_hint.clone()),
    };

    let ResponseInputItem::FunctionCallOutput {
        output: response_output,
        ..
    } = output.to_response_item("call-1", &function_payload())
    else {
        panic!("imagegen should return function tool output");
    };
    let FunctionCallOutputBody::ContentItems(content_items) = response_output.body else {
        panic!("imagegen output should contain generated image bytes");
    };
    assert_eq!(
        content_items,
        vec![
            FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from(format!("data:image/png;base64,{RESULT}"))
                },
                detail: Some(DEFAULT_IMAGE_DETAIL),
            },
            FunctionCallOutputContentItem::InputText { text: output_hint },
        ]
    );
}

#[test]
fn generated_output_returns_generated_image_helper_input_in_code_mode() {
    let output = GeneratedImageOutput {
        result: Arc::from(RESULT),
        output_hint: Some("generated image save hint".to_string()),
    };

    assert_eq!(
        output.code_mode_result(&function_payload()).into_json(),
        serde_json::json!({
            "image_url": format!("data:image/png;base64,{RESULT}"),
            "output_hint": "generated image save hint",
        })
    );
}

#[test]
fn generated_output_omits_oversized_output_hint() {
    let long_path = "x".repeat(1024);
    let output = GeneratedImageOutput {
        result: Arc::from(RESULT),
        output_hint: image_generation_output_hint(long_path),
    };

    assert_eq!(
        output.code_mode_result(&function_payload()).into_json(),
        serde_json::json!({
            "image_url": format!("data:image/png;base64,{RESULT}"),
        })
    );

    let ResponseInputItem::FunctionCallOutput {
        output: response_output,
        ..
    } = output.to_response_item("call-1", &function_payload())
    else {
        panic!("imagegen should return function tool output");
    };
    let FunctionCallOutputBody::ContentItems(content_items) = response_output.body else {
        panic!("imagegen output should contain generated image bytes");
    };
    assert_eq!(
        content_items,
        vec![FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from(format!("data:image/png;base64,{RESULT}"))
            },
            detail: Some(DEFAULT_IMAGE_DETAIL),
        }]
    );
}

fn input_image(image: &str) -> ContentItem {
    ContentItem::InputImage {
        image: ImageReference::Inline {
            image_url: Arc::from(format!("data:image/png;base64,{image}")),
        },
        detail: None,
    }
}

fn image_output(image: &str) -> FunctionCallOutputPayload {
    FunctionCallOutputPayload::from_content_items(vec![FunctionCallOutputContentItem::InputImage {
        image: ImageReference::Inline {
            image_url: Arc::from(format!("data:image/png;base64,{image}")),
        },
        detail: None,
    }])
}

fn expected_edit_request(prompt: &str, images: &[&str]) -> ImageEditRequest {
    ImageEditRequest {
        output: None,
        images: images
            .iter()
            .map(|image| ImageReference::Inline {
                image_url: Arc::from(format!("data:image/png;base64,{image}")),
            })
            .collect(),
        prompt: prompt.to_string(),
        background: Some(ImageBackground::Opaque),
        model: "gpt-image-2".to_string(),
        n: None,
        quality: Some(ImageQuality::Auto),
        size: Some("auto".to_string()),
    }
}

fn function_payload() -> ToolPayload {
    ToolPayload::Function {
        arguments: "{}".to_string(),
    }
}

#[tokio::test]
async fn saved_image_hint_requires_access_to_the_actual_output_owner() {
    let directory = tempfile::tempdir().unwrap();
    let root = AbsolutePathBuf::from_absolute_path(directory.path()).unwrap();
    let access = FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS);
    let cwd = PathUri::from_abs_path(&root);
    let remote = ToolEnvironment::new("build".into(), cwd, &access);
    // A configured output directory is local, even on a remote turn.
    for (save_root, owner) in [(Some(&root), "local"), (None, "build")] {
        let saved =
            save_image_generation_result(save_root, Some(&remote), "session", owner, RESULT)
                .await
                .unwrap();
        assert_eq!(std::fs::read(&saved.path).unwrap(), b"png");
        let (native, uri) = saved.paths();
        assert_eq!(uri.unwrap().environment_id(), owner);
        let hint = saved.output_hint(Some("build"), Some("env731"));
        assert!(hint.contains(saved.path.to_str().unwrap()));
        assert_eq!(hint.contains("env731"), owner == "local");
        assert_eq!(
            saved.output_hint(Some("other"), /*local_name*/ None),
            super::IMAGE_DISPLAY_HINT
        );
        assert_eq!(native.unwrap().as_str(), saved.path.to_str().unwrap());
    }

    let custom = super::SavedImage {
        owner: "ccarenv_b64_AbC".into(),
        path: root.join("result.png"),
    };
    assert_eq!(custom.paths(), (Some(custom.path.into()), None));
    #[cfg(unix)]
    {
        let remote = super::SavedImage {
            owner: "build".into(),
            path: AbsolutePathBuf::from_absolute_path("/C:/work/image.png").unwrap(),
        };
        assert_eq!(remote.paths(), (Some(remote.path.into()), None));
    }
}
