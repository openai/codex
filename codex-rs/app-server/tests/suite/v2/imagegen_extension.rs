use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_chatgpt_auth;
use base64::Engine;
use codex_app_server_protocol::GeneratedImageRef;
use codex_app_server_protocol::ImageGenerationFailure;
use codex_app_server_protocol::ImageGenerationInputImage;
use codex_app_server_protocol::ImageGenerationItem;
use codex_app_server_protocol::ImageReference as V2ImageReference;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::SandboxMode;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use codex_config::types::AuthCredentialsStoreMode;
use codex_features::Feature;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::is_remote_test_environment;
use core_test_support::responses;
use core_test_support::skip_if_remote;
use core_test_support::skip_if_wine_exec;
use pretty_assertions::assert_eq;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::analytics::mount_analytics_capture;
use super::analytics::wait_for_analytics_event;

const RESULT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
// Two one-pixel frames, red then blue, with a 200 ms frame duration.
const ANIMATED_RESULT: &str = "R0lGODlhAQABAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAFAAAACwAAAAAAQABAAAIBAABBAQAIfkEARQAAQAsAAAAAAEAAQCBAAD/AAAAAAAAAAAACAQAAQQEADs=";
const TINY_PNG_BYTES: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[derive(Clone, Copy)]
enum ImagegenTestMode {
    Direct,
    CodeModeOnly,
}

// macOS and Windows Bazel CI can spend tens of seconds starting app-server
// subprocesses or processing test RPCs under load.
#[cfg(any(target_os = "macos", windows))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(not(any(target_os = "macos", windows)))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[test_case(Some(true), "transparent", false; "transparent")]
#[test_case(Some(false), "opaque", false; "opaque")]
#[test_case(None, "opaque", false; "omitted_defaults_to_opaque")]
#[test_case(None, "opaque", true; "gif")]
#[tokio::test]
async fn standalone_image_generation_returns_saved_path_hint_to_model(
    requested_transparent_background: Option<bool>,
    expected_background: &str,
    gif_enabled: bool,
) -> Result<()> {
    let call_id = "image-run-1";
    let (result, extension) = if gif_enabled {
        (ANIMATED_RESULT, "gif")
    } else {
        (RESULT, "png")
    };
    let expected_metadata = if gif_enabled {
        json!({})
    } else {
        json!({
            "entries": [{"name": "first", "value": 1.5}],
            "futureKey": {"nestedKey": [false, 0, null]}
        })
    };
    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/api/codex/images/generations"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-imagegen-request-id", "req-imagegen-123")
                .set_body_json(json!({
                    "created": 1,
                    "background": "opaque",
                    "data": [
                        {"b64_json": result, "generation_id": "gen-image-123", "image_metadata": expected_metadata},
                        {"b64_json": "ignored", "generation_id": "gen-other"},
                    ],
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut arguments = imagegen_arguments("paint a blue whale", requested_transparent_background);

    if gif_enabled {
        arguments["gif"] = json!({"frame_count": 2, "frame_duration_ms": 200});
    }

    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &arguments.to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    mount_analytics_capture(&server, codex_home.path()).await?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let mut config = std::collections::HashMap::from([(
        "responses_api_metadata".to_string(),
        json!({
            "display_name": "Image test 🚀",
        }),
    )]);
    if gif_enabled {
        config.insert(
            "features.image_generation_animation".to_string(),
            json!(true),
        );
    }
    let turn_id = start_turn(
        &mut mcp,
        ThreadStartParams {
            service_name: Some("chatgpt_cca".to_string()),
            config: Some(config),
            ..Default::default()
        },
        TurnStartParams {
            input: vec![V2UserInput::Text {
                text: "Generate an image".to_string(),
                text_elements: Vec::new(),
            }],
            turn_trigger: Some("page_prompt".to_string()),
            ..Default::default()
        },
    )
    .await?;

    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(&mut mcp),
    )
    .await??;
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let ThreadItemPayload::ImageGeneration(ImageGenerationItem {
        status,
        revised_prompt,
        image,
        transparent_background,
        saved_path: Some(saved_path),
        generation_id,
        image_metadata,
        ..
    }) = completed.item.payload
    else {
        panic!("expected completed image generation item with saved path");
    };
    assert_eq!(status, "completed");
    assert_eq!(revised_prompt.as_deref(), Some("paint a blue whale"));
    assert_eq!(generation_id.as_deref(), Some("gen-image-123"));
    assert_eq!(Some(&image_metadata), expected_metadata.as_object());
    assert_eq!(
        image,
        GeneratedImageRef::Inline {
            result: Arc::from(result),
        }
    );
    assert_eq!(transparent_background, Some(false));
    let saved_path = saved_path
        .to_inferred_abs_path()
        .context("expected local output")?;
    let expected_codex_home = AbsolutePathBuf::try_from(codex_home.path().canonicalize()?)?;
    assert!(
        saved_path
            .as_path()
            .starts_with(expected_codex_home.join("generated_images"))
    );
    assert_eq!(
        std::fs::read(&saved_path)?,
        base64::engine::general_purpose::STANDARD.decode(result)?
    );
    assert_eq!(
        saved_path.extension().and_then(|ext| ext.to_str()),
        Some(extension)
    );

    let image_request = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?
        .into_iter()
        .find(|request| request.url.path() == "/api/codex/images/generations")
        .context("image generation request should be sent")?;
    let mut expected_request = json!({
        "prompt": "paint a blue whale",
        "background": expected_background,
        "model": "gpt-image-2",
        "quality": "auto",
        "size": "auto",
    });
    if gif_enabled {
        expected_request["output_format"] = json!("gif");
        expected_request["frame_count"] = json!(2);
        expected_request["frame_duration_ms"] = json!(200);
    }
    assert_eq!(
        image_request.body_json::<serde_json::Value>()?,
        expected_request
    );
    assert_eq!(
        image_request
            .headers
            .get("originator")
            .context("standalone image generation should include the thread originator")?
            .to_str()
            .context("standalone image generation originator should be valid ASCII")?,
        "chatgpt_cca"
    );
    assert_image_turn_id_header(&image_request, &turn_id)?;
    let metadata = serde_json::from_str::<serde_json::Value>(
        image_request
            .headers
            .get("x-codex-turn-metadata")
            .context("image request should include the current turn metadata")?
            .to_str()?,
    )?;
    assert_eq!(metadata["display_name"], "Image test 🚀");
    assert_eq!(metadata["turn_trigger"], "page_prompt");

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[1].body_json().to_string().contains("futureKey"),
        "surface metadata must stay out of the model request"
    );
    let output = requests[1].function_call_output(call_id);
    if !gif_enabled {
        assert_eq!(
            output["output"][0],
            json!({
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{RESULT}"),
                "detail": "high",
            })
        );
    }
    let items = output["output"]
        .as_array()
        .context("expected image output")?;
    assert_save_hint(&items[1..], Some(saved_path.as_path()));
    assert!(
        !requests[1]
            .message_input_texts("developer")
            .iter()
            .any(|text| text.contains("Generated images are saved to")),
        "standalone image generation should not emit the legacy developer-message hint"
    );

    let event = wait_for_analytics_event(
        &server,
        DEFAULT_READ_TIMEOUT,
        "codex_image_generation_event",
    )
    .await?;
    assert_eq!(
        event["event_params"]["imagegen_request_id"],
        json!("req-imagegen-123")
    );
    assert_eq!(
        event["event_params"]["generation_id"],
        json!("gen-image-123")
    );

    Ok(())
}

#[derive(Clone, Copy)]
enum ImagegenInput {
    PromptOnly,
    ReferencedFile,
}

#[test_case(ImagegenInput::PromptOnly; "prompt_only")]
#[test_case(ImagegenInput::ReferencedFile; "referenced_file")]
#[tokio::test]
async fn transparent_image_preserves_output_metadata_and_persisted_history(
    input: ImagegenInput,
) -> Result<()> {
    let call_id = "transparent-image-run-1";
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    let mut arguments = json!({
        "prompt": "a blue whale on a transparent background",
        "transparent_background": true,
    });
    let expected_inputs = match input {
        ImagegenInput::PromptOnly => {
            mount_image_response_with_background(&server, "transparent").await;
            Vec::new()
        }
        ImagegenInput::ReferencedFile => {
            skip_if_remote!(
                Ok(()),
                "remote executors use different imagegen storage approaches, so host-local image paths are unavailable"
            );
            let path =
                AbsolutePathBuf::from_absolute_path(codex_home.path().join("reference.png"))?;
            std::fs::write(path.as_path(), TINY_PNG_BYTES)?;
            arguments["referenced_image_paths"] = json!([path]);
            mount_image_edit_response(&server).await;
            vec![ImageGenerationInputImage {
                path_uri: Some(super::local_file(&path)),
                path: path.into(),
                sha256: format!("{:x}", Sha256::digest(TINY_PNG_BYTES)),
            }]
        }
    };
    responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &arguments.to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(&mut mcp, image_blob_thread_params()).await?;

    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(&mut mcp),
    )
    .await??;
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let thread_id = completed.thread_id;
    let ThreadItemPayload::ImageGeneration(generated) = completed.item.payload else {
        panic!("expected completed image-generation item");
    };
    assert_eq!(generated.status, "completed");
    assert_eq!(
        generated.image,
        GeneratedImageRef::Inline {
            result: Arc::from(RESULT),
        }
    );
    assert_eq!(generated.transparent_background, Some(true));
    assert_eq!(generated.generation_id.as_deref(), Some("gen-transparent"));
    assert_eq!(generated.input_images, expected_inputs);
    assert_eq!(
        generated.image_metadata.get("futureKey"),
        Some(&json!({"nestedKey": [0, false, null]}))
    );

    drop(mcp);
    assert_image_blob_in_rollout(codex_home.path(), &thread_id, "item_completed").await?;
    let mut resumed = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let read_id = resumed
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread_id.clone(),
            include_turns: true,
        })
        .await?;
    let read: ThreadReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, resumed.read_response(read_id)).await??;
    let resume_id = resumed
        .send_thread_resume_request(ThreadResumeParams {
            thread_id,
            ..Default::default()
        })
        .await?;
    let resume: ThreadResumeResponse =
        timeout(DEFAULT_READ_TIMEOUT, resumed.read_response(resume_id)).await??;
    for (method, thread) in [
        ("thread/read", read.thread),
        ("thread/resume", resume.thread),
    ] {
        let image = thread
            .turns
            .iter()
            .flat_map(Turn::item_payloads)
            .find_map(|item| match item {
                ThreadItemPayload::ImageGeneration(item) => Some(item),
                _ => None,
            });
        assert_eq!(image, Some(&generated), "unexpected image in {method}");
    }

    Ok(())
}

#[test_case(SandboxMode::DangerFullAccess; "full_access")]
#[test_case(SandboxMode::WorkspaceWrite; "workspace_write")]
#[tokio::test]
async fn workspace_image_can_be_edited_at_the_reported_path(sandbox: SandboxMode) -> Result<()> {
    skip_if_wine_exec!(
        Ok(()),
        "workspace saves require a host-compatible executor path"
    );
    let (home, server, mut app) = workspace_imagegen_server(sandbox).await?;
    let path = app
        .auto_env()?
        .cwd()
        .join("generated_images")
        .join("original.png");
    mount_image_edit_response(&server).await;
    let responses = responses::mount_sse_sequence(
        &server,
        vec![
            image_call("original", json!({"prompt": "draw a vase"})),
            image_call(
                "edit",
                json!({"prompt": "make it blue", "referenced_image_paths": [&path]}),
            ),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-3"),
            ]),
        ],
    )
    .await;

    start_image_generation_turn(&mut app, workspace_image_params(sandbox)).await?;
    let original = completed_image(&mut app).await?;
    assert_eq!(original.saved_path, Some(path.clone().into()));
    let edit = completed_image(&mut app).await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let output = responses.requests()[1].function_call_output("original");
    let hint = output["output"][1]["text"]
        .as_str()
        .context("missing path hint")?;
    assert!(hint.contains(&path.display().to_string()));
    assert_eq!(edit.status, "completed");
    assert_eq!(
        edit.input_images,
        vec![ImageGenerationInputImage {
            path_uri: Some(*original.saved_path_uri.context("missing saved image URI")?),
            path: path.into(),
            sha256: format!("{:x}", Sha256::digest(TINY_PNG_BYTES)),
        }]
    );
    assert!(!home.path().join("generated_images").exists());
    Ok(())
}

#[tokio::test]
async fn workspace_save_denied_returns_image_without_host_fallback() -> Result<()> {
    let sandbox = SandboxMode::ReadOnly;
    let (home, server, mut app) = workspace_imagegen_server(sandbox).await?;
    let responses = responses::mount_sse_sequence(
        &server,
        vec![
            image_call("original", json!({"prompt": "draw a vase"})),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    start_image_generation_turn(&mut app, workspace_image_params(sandbox)).await?;
    let image = completed_image(&mut app).await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    assert_eq!(image.status, "completed");
    assert_eq!(image.saved_path, None);
    assert!(!home.path().join("generated_images").exists());
    let output = responses.requests()[1].function_call_output("original");
    assert_eq!(
        output["output"],
        json!([{
            "type": "input_image",
            "image_url": TINY_PNG_DATA_URL,
            "detail": "high",
        }])
    );
    Ok(())
}

async fn workspace_imagegen_server(
    sandbox: SandboxMode,
) -> Result<(TempDir, MockServer, TestAppServer)> {
    let server = responses::start_mock_server().await;
    mount_image_response_with_background(&server, "opaque").await;
    let home = TempDir::new()?;
    create_config_toml(home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut builder = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)]);
    if cfg!(windows) && sandbox == SandboxMode::WorkspaceWrite {
        // Only the standard app-server dispatches the Windows sandbox wrapper.
        // Without a backend, Windows downgrades workspace-write to read-only.
        builder = builder.with_args(&["-c", r#"windows.sandbox="unelevated""#]);
    } else if !is_remote_test_environment() {
        // Exercise the remote executor protocol even in a local test run.
        builder = builder.with_exec_server_delay(Duration::ZERO);
    }
    let app = builder
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    Ok((home, server, app))
}

fn workspace_image_params(sandbox: SandboxMode) -> ThreadStartParams {
    ThreadStartParams {
        sandbox: Some(sandbox),
        config: Some(
            [(
                "tools.image_generation.storage".to_string(),
                json!("workspace"),
            )]
            .into(),
        ),
        ..Default::default()
    }
}

fn image_call(id: &str, arguments: serde_json::Value) -> String {
    let response_id = format!("resp-{id}");
    responses::sse(vec![
        responses::ev_response_created(&response_id),
        responses::ev_function_call_with_namespace(
            id,
            "image_gen",
            "imagegen",
            &arguments.to_string(),
        ),
        responses::ev_completed(&response_id),
    ])
}

async fn completed_image(app: &mut TestAppServer) -> Result<ImageGenerationItem> {
    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(app),
    )
    .await??;
    let ThreadItemPayload::ImageGeneration(image) = completed.item.payload else {
        unreachable!("waited for an image generation item");
    };
    Ok(image)
}

#[tokio::test]
async fn automatic_image_background_preserves_unknown_transparency() -> Result<()> {
    let call_id = "automatic-image-run-1";
    let server = responses::start_mock_server().await;
    mount_image_response_with_background(&server, "auto").await;
    responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &json!({"prompt": "paint a blue whale"}).to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(&mut mcp, ThreadStartParams::default()).await?;
    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(&mut mcp),
    )
    .await??;
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let ThreadItemPayload::ImageGeneration(image) = completed.item.payload else {
        panic!("expected completed image-generation item");
    };
    assert_eq!(image.transparent_background, None);
    let value = serde_json::to_value(&image)?;
    assert_eq!(
        value.get("transparentBackground"),
        Some(&serde_json::Value::Null),
        "v2 image-generation items must always include nullable transparency metadata"
    );
    Ok(())
}

#[test_case(json!(null); "null")]
#[test_case(json!("true"); "string")]
#[test_case(json!(1); "number")]
#[tokio::test]
async fn invalid_transparent_background_does_not_dispatch(
    transparent_background: serde_json::Value,
) -> Result<()> {
    let call_id = "invalid-background";
    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &json!({
                        "prompt": "paint a blue whale",
                        "transparent_background": transparent_background,
                    })
                    .to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "The background argument was invalid."),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(&mut mcp, ThreadStartParams::default()).await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    let output = requests[1].function_call_output(call_id);
    assert!(
        output["output"]
            .as_str()
            .is_some_and(|text| text.contains("expected a boolean")),
        "the model should receive the argument validation error: {output}"
    );
    assert!(
        server
            .received_requests()
            .await
            .context("failed to fetch received requests")?
            .iter()
            .all(|request| !request.url.path().starts_with("/api/codex/images/"))
    );
    Ok(())
}

#[test_case(ImagegenInput::PromptOnly; "prompt_only")]
#[test_case(ImagegenInput::ReferencedFile; "referenced_file")]
#[tokio::test]
async fn standalone_image_generation_failure_emits_terminal_item(
    input: ImagegenInput,
) -> Result<()> {
    let call_id = "image-run-failed";
    let server = responses::start_mock_server().await;
    let codex_home = TempDir::new()?;
    let mut arguments = json!({"prompt": "paint a blue whale"});
    let image_endpoint = match input {
        ImagegenInput::PromptOnly => "/api/codex/images/generations",
        ImagegenInput::ReferencedFile => {
            skip_if_remote!(
                Ok(()),
                "remote executors use different imagegen storage approaches, so host-local image paths are unavailable"
            );
            let input_path = codex_home.path().join("reference.png");
            std::fs::write(&input_path, TINY_PNG_BYTES)?;
            arguments["referenced_image_paths"] = json!([input_path]);
            "/api/codex/images/edits"
        }
    };
    Mock::given(method("POST"))
        .and(path(image_endpoint))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("x-codex-imagegen-request-id", "req-imagegen-failed-123")
                .set_body_string("image backend failed"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &arguments.to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "I could not generate the image."),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(&mut mcp, ThreadStartParams::default()).await?;

    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(&mut mcp),
    )
    .await??;
    assert_eq!(
        completed.item.payload,
        ThreadItemPayload::ImageGeneration(ImageGenerationItem {
            saved_path_display: None,
            saved_path_uri: None,
            id: call_id.to_string(),
            status: "failed".to_string(),
            revised_prompt: Some("paint a blue whale".to_string()),
            image: GeneratedImageRef::Inline {
                result: Arc::default(),
            },
            transparent_background: None,
            failure: None,
            saved_path: None,
            input_images: Vec::new(),
            imagegen_request_id: None,
            generation_id: None,
            image_metadata: Default::default(),
        })
    );

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    let (output, _) = requests[1]
        .function_call_output_content_and_success(call_id)
        .context("image generation function output should be present")?;
    assert_eq!(
        output.as_deref(),
        Some(
            "image generation failed: http 500 Internal Server Error: Some(\"image backend failed\")"
        )
    );

    let event = wait_for_analytics_event(
        &server,
        DEFAULT_READ_TIMEOUT,
        "codex_image_generation_event",
    )
    .await?;
    assert_eq!(
        event["event_params"]["imagegen_request_id"],
        json!("req-imagegen-failed-123")
    );

    Ok(())
}

#[test_case("image_gen", "x-image-gen-primary", Some(1_786_150_800); "image_count")]
#[test_case("imagegen_premium", "x-imagegen-premium-primary", None; "imagegen_premium")]
#[tokio::test]
async fn image_generation_usage_limit_preserves_correlated_failure_metadata(
    limit_id: &str,
    window_header: &str,
    body_reset_at: Option<i64>,
) -> Result<()> {
    let call_id = "image-run-limited";
    let window_reset_at = 1_786_154_400;
    let expected_failure = ImageGenerationFailure::UsageLimitExceeded {
        limit_id: limit_id.to_string(),
        resets_at: Some(body_reset_at.unwrap_or(window_reset_at)),
    };
    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/api/codex/images/generations"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-codex-active-limit", limit_id)
                .insert_header(format!("{window_header}-used-percent"), "100")
                .insert_header(format!("{window_header}-window-minutes"), "1440")
                .insert_header(
                    format!("{window_header}-reset-at"),
                    window_reset_at.to_string(),
                )
                .set_body_json(json!({
                    "error": {
                        "type": "usage_limit_reached",
                        "message": "image limit reached",
                        "resets_at": body_reset_at,
                        "plan_type": "plus"
                    }
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &json!({"prompt": "paint a blue whale"}).to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "The image limit was reached."),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(&mut mcp, ThreadStartParams::default()).await?;

    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(&mut mcp),
    )
    .await??;
    let thread_id = completed.thread_id.clone();
    let ThreadItemPayload::ImageGeneration(image) = completed.item.payload else {
        panic!("expected failed image-generation item");
    };
    assert_eq!(image.id, call_id);
    assert_eq!(image.status, "failed");
    assert_eq!(image.failure.as_ref(), Some(&expected_failure));

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let read_id = mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread_id.clone(),
            include_turns: true,
        })
        .await?;
    let ThreadReadResponse { thread, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    let persisted_failure = thread
        .turns
        .iter()
        .flat_map(Turn::item_payloads)
        .find_map(|item| match item {
            ThreadItemPayload::ImageGeneration(item) if item.id == call_id => item.failure.as_ref(),
            _ => None,
        });
    assert_eq!(persisted_failure, Some(&expected_failure));

    let resume_id = mcp
        .send_thread_resume_request(ThreadResumeParams {
            thread_id,
            ..Default::default()
        })
        .await?;
    let ThreadResumeResponse { thread, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(resume_id)).await??;
    let resumed_failure = thread
        .turns
        .iter()
        .flat_map(Turn::item_payloads)
        .find_map(|item| match item {
            ThreadItemPayload::ImageGeneration(item) if item.id == call_id => item.failure.as_ref(),
            _ => None,
        });
    assert_eq!(resumed_failure, Some(&expected_failure));

    Ok(())
}

#[test_case(Some(true), "transparent"; "transparent")]
#[test_case(Some(false), "opaque"; "opaque")]
#[test_case(None, "opaque"; "omitted_defaults_to_opaque")]
#[tokio::test]
async fn standalone_image_edit_uses_attached_model_visible_image(
    requested_transparent_background: Option<bool>,
    expected_background: &str,
) -> Result<()> {
    skip_if_remote!(
        Ok(()),
        "remote executors use different imagegen storage approaches, so host-local image paths are unavailable"
    );

    let mut expected_input_path = None;
    let (edit_request, completed_image) = run_image_edit_test(|codex_home| {
        let image_path = codex_home.join("attached.png");
        std::fs::write(&image_path, TINY_PNG_BYTES)?;
        expected_input_path = Some(AbsolutePathBuf::from_absolute_path(&image_path)?);
        let mut arguments = imagegen_arguments("add a red hat", requested_transparent_background);
        arguments["referenced_image_paths"] = json!([image_path.display().to_string()]);
        Ok((
            arguments,
            vec![
                V2UserInput::Text {
                    text: "Edit the attached image".to_string(),
                    text_elements: Vec::new(),
                },
                V2UserInput::LocalImage {
                    path: image_path,
                    detail: None,
                },
            ],
        ))
    })
    .await?;
    assert_eq!(
        edit_request,
        json!({
            "prompt": "add a red hat",
            "images": [{"image_url": TINY_PNG_DATA_URL}],
            "background": expected_background,
            "model": "gpt-image-2",
            "quality": "auto",
            "size": "auto",
        })
    );

    assert_eq!(
        completed_image.input_images,
        vec![ImageGenerationInputImage {
            path_uri: expected_input_path.as_deref().map(super::local_file),
            path: expected_input_path.expect("input path").into(),
            sha256: format!("{:x}", Sha256::digest(TINY_PNG_BYTES)),
        }]
    );

    Ok(())
}

#[test_case(Some(true), "transparent"; "transparent")]
#[test_case(Some(false), "opaque"; "opaque")]
#[test_case(None, "opaque"; "omitted_defaults_to_opaque")]
#[tokio::test]
async fn transparent_image_edit_preserves_metadata_and_recent_pathless_image(
    requested_transparent_background: Option<bool>,
    expected_background: &str,
) -> Result<()> {
    let image_url = TINY_PNG_DATA_URL;
    let (edit_request, completed_image) = run_image_edit_test(|_| {
        let mut arguments = imagegen_arguments("add a red hat", requested_transparent_background);
        arguments["num_last_images_to_include"] = json!(1);
        Ok((
            arguments,
            vec![
                V2UserInput::Text {
                    text: "Edit the attached image".to_string(),
                    text_elements: Vec::new(),
                },
                V2UserInput::Image {
                    image: V2ImageReference::Inline {
                        url: Arc::from(image_url),
                    },
                    detail: None,
                },
            ],
        ))
    })
    .await?;
    assert_eq!(
        edit_request,
        json!({
            "prompt": "add a red hat",
            "images": [{"image_url": image_url}],
            "background": expected_background,
            "model": "gpt-image-2",
            "quality": "auto",
            "size": "auto",
        })
    );
    assert_eq!(completed_image.transparent_background, Some(true));

    Ok(())
}

#[tokio::test]
async fn standalone_image_generation_is_exposed_in_code_mode_only() -> Result<()> {
    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "Done"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(
        codex_home.path(),
        &server.uri(),
        ImagegenTestMode::CodeModeOnly,
    )?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(
        &mut mcp,
        ThreadStartParams {
            config: Some(
                [
                    ("features.defer_image_generation".into(), json!(false)),
                    (
                        "features.image_generation_prompt_guidance".into(),
                        json!(true),
                    ),
                    (
                        "features.image_generation_minimal_rewrite".into(),
                        json!(true),
                    ),
                ]
                .into(),
            ),
            ..Default::default()
        },
    )
    .await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let request = response_mock.single_request();
    assert!(!request.body_contains_text("Preserve the user's request in their own words"));
    assert!(!request.body_contains_text("Describe the intended effect"));
    assert!(!request.body_contains_text("Use placeholders where missing information would help"));
    assert!(request.body_contains_text(
        r#"declare const tools: { image_gen__imagegen(args: {
  num_last_images_to_include?: number | null;
  prompt: string;
  referenced_image_paths?: Array<string> | null;
  // Whether the output should have a transparent background. Defaults to false.
  transparent_background?: boolean;
}): Promise<{ image_url: string; output_hint?: string; }>; };"#
    ));

    Ok(())
}

#[cfg(not(windows))]
#[test_case(Some(true), "transparent"; "transparent")]
#[test_case(Some(false), "opaque"; "opaque")]
#[test_case(None, "opaque"; "omitted_defaults_to_opaque")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_image_generation_is_callable_from_code_mode_only(
    requested_transparent_background: Option<bool>,
    expected_background: &str,
) -> Result<()> {
    let call_id = "code-mode-image-run-1";
    let server = responses::start_mock_server().await;
    mount_image_response_with_background(&server, "opaque").await;
    let arguments = imagegen_arguments("paint a blue whale", requested_transparent_background);

    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_custom_tool_call(
                    call_id,
                    "exec",
                    &format!(
                        r#"
const result = await tools.image_gen__imagegen({arguments});
generatedImage(result);
"#
                    ),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(
        codex_home.path(),
        &server.uri(),
        ImagegenTestMode::CodeModeOnly,
    )?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_image_generation_turn(&mut mcp, image_blob_thread_params()).await?;
    let completed: TurnCompletedNotification = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_notification("turn/completed"),
    )
    .await??;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body_contains_text("image_gen__imagegen"));
    let output = requests[1].custom_tool_call_output(call_id);
    assert_eq!(
        output["output"][1],
        json!({
            "type": "input_image",
            "image_url": format!("data:image/png;base64,{RESULT}"),
            "detail": "high",
        })
    );
    let items = output["output"]
        .as_array()
        .context("expected image output")?;
    assert_save_hint(&items[2..], /*saved_path*/ None);
    let image_request = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?
        .into_iter()
        .find(|request| request.url.path() == "/api/codex/images/generations")
        .context("image generation request should be sent")?;
    assert_eq!(
        image_request.body_json::<serde_json::Value>()?,
        json!({
            "prompt": "paint a blue whale",
            "background": expected_background,
            "model": "gpt-image-2",
            "quality": "auto",
            "size": "auto",
        })
    );

    drop(mcp);
    assert_image_blob_in_rollout(
        codex_home.path(),
        &completed.thread_id,
        "custom_tool_call_output",
    )
    .await
}

#[cfg(not(windows))]
#[test_case(false, false; "control")]
#[test_case(false, true; "minimal_rewrite_requires_guidance")]
#[test_case(true, false; "contextual")]
#[test_case(true, true; "minimal_rewrite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_gif_edit_from_code_mode_preserves_animation_and_api_defaults(
    prompt_guidance: bool,
    minimal_rewrite: bool,
) -> Result<()> {
    let call_id = "code-mode-gif-edit";
    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/api/codex/images/edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "background": "opaque",
            "data": [{"b64_json": ANIMATED_RESULT}],
        })))
        .expect(1)
        .mount(&server)
        .await;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_custom_tool_call(
                    call_id,
                    "exec",
                    r#"
const imagegen = ALL_TOOLS.find(tool => tool.name === "image_gen__imagegen");
const result = await tools[imagegen.name]({
  prompt: "animate the attached image",
  gif: {},
  num_last_images_to_include: 1,
});
text(result.image_url);
generatedImage(result);
text(imagegen.description);
"#,
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    create_config_toml(
        codex_home.path(),
        &server.uri(),
        ImagegenTestMode::CodeModeOnly,
    )?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    start_turn(
        &mut mcp,
        ThreadStartParams {
            model: Some("gpt-5.5".into()),
            config: Some(
                [
                    ("features.image_generation_animation".into(), json!(true)),
                    ("features.defer_image_generation".into(), json!(true)),
                    (
                        "features.image_generation_prompt_guidance".into(),
                        json!(prompt_guidance),
                    ),
                    (
                        "features.image_generation_minimal_rewrite".into(),
                        json!(minimal_rewrite),
                    ),
                ]
                .into(),
            ),
            ..Default::default()
        },
        TurnStartParams {
            input: vec![
                V2UserInput::Text {
                    text: "Animate the attached image".to_string(),
                    text_elements: Vec::new(),
                },
                V2UserInput::Image {
                    image: V2ImageReference::Inline {
                        url: Arc::from(TINY_PNG_DATA_URL),
                    },
                    detail: None,
                },
            ],
            ..Default::default()
        },
    )
    .await?;
    let completed = wait_for_image_generation_completed(&mut mcp).await?;
    mcp.read_stream_until_notification_message("turn/completed")
        .await?;

    let ThreadItemPayload::ImageGeneration(image) = completed.item.payload else {
        panic!("expected a completed image generation item");
    };
    let saved_path = image
        .saved_path
        .as_ref()
        .and_then(codex_utils_path_uri::LegacyAppPathString::to_inferred_abs_path)
        .context("GIF should be saved locally")?;
    assert_eq!(
        image,
        ImageGenerationItem {
            saved_path_display: None,
            saved_path_uri: Some(Box::new(super::local_file(&saved_path))),
            id: image.id.clone(),
            status: "completed".to_string(),
            revised_prompt: Some("animate the attached image".to_string()),
            image: GeneratedImageRef::Inline {
                result: Arc::from(ANIMATED_RESULT),
            },
            transparent_background: Some(false),
            failure: None,
            saved_path: Some(saved_path.clone().into()),
            input_images: Vec::new(),
            imagegen_request_id: None,
            generation_id: None,
            image_metadata: Default::default(),
        }
    );
    assert_eq!(
        saved_path.extension().and_then(|ext| ext.to_str()),
        Some("gif")
    );
    assert_eq!(
        std::fs::read(&saved_path)?,
        base64::engine::general_purpose::STANDARD.decode(ANIMATED_RESULT)?
    );

    let image_request = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?
        .into_iter()
        .find(|request| request.url.path() == "/api/codex/images/edits")
        .context("image edit request should be sent")?;
    // Empty GIF options leave frame count and duration to the Images API defaults.
    assert_eq!(
        image_request.body_json::<serde_json::Value>()?,
        json!({
            "prompt": "animate the attached image",
            "images": [{"image_url": TINY_PNG_DATA_URL}],
            "output_format": "gif",
            "background": "opaque",
            "model": "gpt-image-2",
            "quality": "auto",
            "size": "auto",
        })
    );

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].body_contains_text("image_gen__imagegen(args:"));
    for (guidance, expected) in [
        (
            "Preserve the user's request in their own words",
            prompt_guidance && !minimal_rewrite,
        ),
        (
            "Describe the intended effect and leave the visual solution open",
            prompt_guidance && minimal_rewrite,
        ),
        (
            "Use placeholders where missing information would help complete the layout",
            prompt_guidance,
        ),
    ] {
        assert!(!requests[0].body_contains_text(guidance));
        assert_eq!(requests[1].body_contains_text(guidance), expected);
    }
    assert!(requests[1].body_contains_text("gif?:"));
    let output = requests[1].custom_tool_call_output(call_id);
    assert_eq!(
        output["output"][1],
        json!({
            "type": "input_text",
            "text": format!("data:image/gif;base64,{ANIMATED_RESULT}"),
        })
    );
    // generatedImage() retains the animation for the user and gives the model a still preview.
    assert_eq!(output["output"][2]["type"], "input_image");
    assert!(
        output["output"][2]["image_url"]
            .as_str()
            .is_some_and(|url| url.starts_with("data:image/png;base64,"))
    );
    let items = output["output"]
        .as_array()
        .context("expected image output")?;
    // The script prints the tool description after the image.
    assert_save_hint(&items[3..items.len() - 1], Some(saved_path.as_path()));
    Ok(())
}

fn assert_save_hint(items: &[serde_json::Value], saved_path: Option<&Path>) {
    let [item] = items else {
        panic!("expected one save hint, got {items:?}");
    };
    let hint = item["text"].as_str().expect("expected a text hint");
    assert!(hint.contains("already displayed to the user"));
    // A remote executor cannot access files saved on the app server.
    let can_access = !is_remote_test_environment();
    assert_eq!(hint.contains("Generated images are saved"), can_access);
    if let Some(path) = saved_path {
        assert_eq!(hint.contains(&path.display().to_string()), can_access);
    }
}

fn imagegen_arguments(prompt: &str, transparent_background: Option<bool>) -> serde_json::Value {
    let mut arguments = json!({"prompt": prompt});
    if let Some(transparent_background) = transparent_background {
        arguments["transparent_background"] = json!(transparent_background);
    }
    arguments
}

fn image_blob_thread_params() -> ThreadStartParams {
    ThreadStartParams {
        history_mode: Some(ThreadHistoryMode::Paginated),
        config: Some(std::collections::HashMap::from([(
            "features.rollout_image_blobs".to_string(),
            json!(true),
        )])),
        ..Default::default()
    }
}

async fn assert_image_blob_in_rollout(
    codex_home: &Path,
    thread_id: &str,
    item_type: &str,
) -> Result<()> {
    let path = codex_rollout::find_thread_path_by_id_str(
        codex_home, thread_id, /*state_db_ctx*/ None,
    )
    .await?
    .context("missing image rollout")?;
    let rollout = std::fs::read_to_string(path)?;
    let kind = format!(r#""type":"{item_type}""#);
    assert!(
        rollout.lines().any(|line| {
            line.contains(&kind) && line.contains(r#""pointer":"#) && !line.contains(RESULT)
        }),
        "missing image reference in {item_type}"
    );
    Ok(())
}

async fn start_image_generation_turn(
    mcp: &mut TestAppServer,
    thread_start_params: ThreadStartParams,
) -> Result<String> {
    start_turn(
        mcp,
        thread_start_params,
        TurnStartParams {
            input: vec![V2UserInput::Text {
                text: "Generate an image".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        },
    )
    .await
}

async fn run_image_edit_test(
    input: impl FnOnce(&Path) -> Result<(serde_json::Value, Vec<V2UserInput>)>,
) -> Result<(serde_json::Value, ImageGenerationItem)> {
    let call_id = "image-edit-1";
    let server = responses::start_mock_server().await;
    mount_image_edit_response(&server).await;

    let codex_home = TempDir::new()?;
    let (arguments, input) = input(codex_home.path())?;
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &arguments.to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    create_config_toml(codex_home.path(), &server.uri(), ImagegenTestMode::Direct)?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let turn_id = start_turn(
        &mut mcp,
        ThreadStartParams {
            service_name: Some("chatgpt_cca".to_string()),
            config: Some(
                [(
                    "responses_api_metadata".to_string(),
                    json!({
                        "display_name": "Image edit test",
                    }),
                )]
                .into(),
            ),
            ..Default::default()
        },
        TurnStartParams {
            input,
            turn_trigger: Some("page_prompt".to_string()),
            ..Default::default()
        },
    )
    .await?;
    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_image_generation_completed(&mut mcp),
    )
    .await??;
    let ThreadItemPayload::ImageGeneration(completed_image) = completed.item.payload else {
        panic!("expected completed image-generation item");
    };
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    assert_eq!(response_mock.requests().len(), 2);
    let requests = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?;
    let image_request = requests
        .iter()
        .find(|request| request.url.path() == "/api/codex/images/edits")
        .context("image edit request should be sent")?;
    assert_eq!(
        image_request
            .headers
            .get("originator")
            .context("standalone image edit should include the thread originator")?
            .to_str()
            .context("standalone image edit originator should be valid ASCII")?,
        "chatgpt_cca"
    );
    assert_image_turn_id_header(image_request, &turn_id)?;
    let metadata = serde_json::from_str::<serde_json::Value>(
        image_request
            .headers
            .get("x-codex-turn-metadata")
            .context("image edit request should include the current turn metadata")?
            .to_str()?,
    )?;
    assert_eq!(metadata["display_name"], "Image edit test");
    assert_eq!(metadata["turn_trigger"], "page_prompt");
    Ok((
        image_request.body_json::<serde_json::Value>()?,
        completed_image,
    ))
}

fn assert_image_turn_id_header(request: &wiremock::Request, expected_turn_id: &str) -> Result<()> {
    let turn_id = request
        .headers
        .get("x-codex-image-turn-id")
        .context("image request should include the current turn id")?
        .to_str()
        .context("image turn id should be valid ASCII")?;
    uuid::Uuid::parse_str(turn_id).context("image turn id should be a UUID")?;
    assert_eq!(turn_id, expected_turn_id);
    Ok(())
}

async fn start_turn(
    mcp: &mut TestAppServer,
    thread_start_params: ThreadStartParams,
    turn_start_params: TurnStartParams,
) -> Result<String> {
    let thread_req = mcp
        .send_thread_start_request_with_auto_env(thread_start_params)
        .await?;
    let ThreadStartResponse { thread, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(thread_req)).await??;

    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id,
            ..turn_start_params
        })
        .await?;
    let TurnStartResponse { turn } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(turn_req)).await??;

    Ok(turn.id)
}

async fn wait_for_image_generation_completed(
    mcp: &mut TestAppServer,
) -> Result<ItemCompletedNotification> {
    loop {
        let completed: ItemCompletedNotification = mcp.read_notification("item/completed").await?;
        if matches!(
            &completed.item.payload,
            ThreadItemPayload::ImageGeneration(_)
        ) {
            return Ok(completed);
        }
    }
}

async fn mount_image_response_with_background(server: &MockServer, background: &str) {
    Mock::given(method("POST"))
        .and(path("/api/codex/images/generations"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-imagegen-request-id", "req-imagegen-123")
                .set_body_json(json!({
                    "created": 1,
                    "background": background,
                    "data": [{
                        "b64_json": RESULT,
                        "generation_id": "gen-transparent",
                        "image_metadata": {"futureKey": {"nestedKey": [0, false, null]}}
                    }],
                })),
        )
        .expect(1)
        .mount(server)
        .await;
}

async fn mount_image_edit_response(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/codex/images/edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "background": "transparent",
            "data": [{
                "b64_json": RESULT,
                "generation_id": "gen-transparent",
                "image_metadata": {"futureKey": {"nestedKey": [0, false, null]}}
            }],
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn create_config_toml(
    codex_home: &Path,
    server_uri: &str,
    mode: ImagegenTestMode,
) -> std::io::Result<()> {
    let mut config = MockResponsesConfig::new(server_uri)
        .with_model_provider("openai-custom")
        .with_provider_name("OpenAI")
        .with_provider_base_url(&format!("{server_uri}/api/codex"))
        .with_root_config(&format!("chatgpt_base_url = \"{server_uri}\""))
        .with_provider_config("supports_websockets = false\nrequires_openai_auth = true");
    if matches!(mode, ImagegenTestMode::CodeModeOnly) {
        config = config.enable_feature(Feature::CodeModeOnly);
    }
    config.write(codex_home)
}
