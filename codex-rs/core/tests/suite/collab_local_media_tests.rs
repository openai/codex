//! Model-supplied media paths are read under the sender's executor permissions.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_protocol::openai_models::InputModality;
use core_test_support::test_codex::TestCodexHarness;
use pretty_assertions::assert_eq;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";

/// Relative attachment paths name files in the sender's workspace, including on a separate executor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_agent_attaches_executor_relative_local_media() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // Two silent samples of unsigned 8-bit mono PCM.
    const WAV: &str = "UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQIAAACAgA==";
    let builder = test_codex().with_model_info_override(INHERITED_MODEL, |model| {
        model.input_modalities.push(InputModality::Audio);
    });
    let harness = TestCodexHarness::with_auto_env_builder(builder).await?;
    harness
        .write_file("clip.wav", STANDARD.decode(WAV)?)
        .await?;
    harness
        .write_file("image.png", STANDARD.decode(PNG)?)
        .await?;
    let requests = mount_sse_sequence(
        harness.server(),
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    SPAWN_CALL_ID,
                    MULTI_AGENT_V1_NAMESPACE,
                    "spawn_agent",
                    &json!({"items": [
                        {"type": "local_audio", "path": "clip.wav"},
                        {"type": "local_image", "path": "image.png", "detail": "original"}
                    ]})
                    .to_string(),
                ),
                ev_completed("spawn"),
            ]),
            sse(vec![ev_completed("done-1")]),
            sse(vec![ev_completed("done-2")]),
        ],
    )
    .await;
    let test = harness.test();
    test.submit_text_turn(TURN_1_PROMPT).await?;
    let child_id = ThreadId::from_string(&wait_for_spawned_thread_id(test).await?)?;
    let child = test.thread_manager.get_thread(child_id).await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let child_request = requests
        .requests()
        .into_iter()
        .find(|request| request.body_json()["client_metadata"]["thread_id"] == child_id.to_string())
        .expect("child model request");
    assert!(
        child_request.has_message_with_input_texts("user", |texts| texts
            == [
                "<audio name=[Audio #1] path=\"clip.wav\">",
                "</audio>",
                "<image name=[Image #1] path=\"image.png\">",
                "</image>",
            ])
    );
    assert_eq!(
        child_request.message_input_audio_urls("user"),
        vec![format!("data:audio/wav;base64,{WAV}")]
    );
    assert_eq!(
        child_request.message_input_image_urls("user"),
        vec![format!("data:image/png;base64,{PNG}")]
    );
    Ok(())
}

/// Denied and oversized attachments must fail before the sender can dispatch it to a child.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collaboration_local_media_obeys_sender_read_and_size_limits() -> Result<()> {
    use codex_protocol::models::MAX_PROMPT_AUDIO_INPUT_BYTES;
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use codex_utils_path_uri::PathUri;

    core_test_support::skip_if_remote!(Ok(()), "creates a host-local symlink to the denied canary");
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let (test, child_id, _) = setup_turn_one_with_spawned_child(
        &server,
        json!({"message": CHILD_PROMPT}),
        /*wait_for_parent_notification*/ true,
        INHERITED_REASONING_EFFORT,
        |builder| builder,
    )
    .await?;
    let outside = tempfile::tempdir()?;
    let canary = outside.path().canonicalize()?.join("canary");
    fs::write(&canary, STANDARD.decode(PNG)?)?;
    let audio_link = test.cwd_path().join("clip.wav");
    let image_link = test.cwd_path().join("image.png");
    std::os::unix::fs::symlink(&canary, &audio_link)?;
    std::os::unix::fs::symlink(&canary, &image_link)?;
    fs::File::create(test.cwd_path().join("large.wav"))?
        .set_len(MAX_PROMPT_AUDIO_INPUT_BYTES as u64 + 1)?;
    let child = test
        .thread_manager
        .get_thread(ThreadId::from_string(&child_id)?)
        .await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let allowed = mount_sse_sequence(&server, vec![
        sse(vec![ev_function_call_with_namespace(
            "allow-symlink", MULTI_AGENT_V1_NAMESPACE, "send_input",
            &json!({"target": child_id, "items": [{"type": "local_image", "path": image_link}]}).to_string(),
        ), ev_completed("allow")]),
        sse(vec![ev_completed("allow-done")]),
    ]).await;
    let id = child_id.clone();
    let child_requests = mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            request
                .headers
                .get("thread-id")
                .is_some_and(|header| header == id.as_str())
        },
        sse(vec![ev_completed("child-allowed")]),
    )
    .await;
    test.submit_text_turn("send the allowed symlink").await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    assert!(allowed.function_call_output_text("allow-symlink").is_some());
    assert_eq!(
        child_requests
            .single_request()
            .message_input_image_urls("user"),
        vec![format!("data:image/png;base64,{PNG}")]
    );
    let child_request_count = server
        .received_requests()
        .await
        .expect("request recording")
        .iter()
        .filter(|request| {
            request
                .headers
                .get("thread-id")
                .is_some_and(|header| header == child_id.as_str())
        })
        .count();

    let mut policy = FileSystemSandboxPolicy::default();
    policy.entries.push(FileSystemSandboxEntry::new(
        FileSystemPath::Path {
            path: PathUri::from_host_native_path(&canary)?,
        },
        FileSystemAccessMode::Deny,
    ));
    let permission_profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Restricted);
    let mut events = Vec::new();
    for (media, path) in [("audio", audio_link), ("image", image_link)] {
        let items = json!([{ "type": "text", "text": "must not reach the child" }, {"type": format!("local_{media}"), "path": path}]);
        for (tool, arguments) in [
            ("spawn_agent", json!({"items": items})),
            ("send_input", json!({"target": child_id, "items": items})),
        ] {
            events.push(ev_function_call_with_namespace(
                &format!("deny-{media}-{tool}"),
                MULTI_AGENT_V1_NAMESPACE,
                tool,
                &arguments.to_string(),
            ));
        }
    }
    events.push(ev_function_call_with_namespace(
        "oversized",
        MULTI_AGENT_V1_NAMESPACE,
        "spawn_agent",
        &json!({"items": [{"type": "local_audio", "path": "large.wav"}]}).to_string(),
    ));
    events.push(ev_function_call_with_namespace(
        "parent-component",
        MULTI_AGENT_V1_NAMESPACE,
        "spawn_agent",
        &json!({"items": [{"type": "local_image", "path": "image.png/../logo.png"}]}).to_string(),
    ));
    events.push(ev_completed("denied"));
    let calls =
        mount_sse_sequence(&server, vec![sse(events), sse(vec![ev_completed("done")])]).await;
    test.submit_turn_with_permission_profile("delegate this clip", permission_profile)
        .await?;
    for media in ["audio", "image"] {
        for tool in ["spawn_agent", "send_input"] {
            let id = format!("deny-{media}-{tool}");
            let error = calls.function_call_output_text(&id).expect("tool result");
            assert!(
                error.starts_with(&format!("failed to read local {media}"))
                    && (error.to_ascii_lowercase().contains("permission denied")
                        || error
                            .to_ascii_lowercase()
                            .contains("operation not permitted")),
                "{error}"
            );
        }
    }
    assert_eq!(
        calls.function_call_output_text("oversized"),
        Some(format!(
            "audio input exceeds {MAX_PROMPT_AUDIO_INPUT_BYTES} bytes"
        ))
    );
    assert_eq!(
        calls.function_call_output_text("parent-component"),
        Some("local media path contains a parent component: image.png/../logo.png".to_string())
    );
    assert!(
        !child.has_active_turn().await,
        "denied input started a child turn"
    );
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("request recording")
            .iter()
            .filter(|request| request
                .headers
                .get("thread-id")
                .is_some_and(|header| header == child_id.as_str()))
            .count(),
        child_request_count
    );
    assert_eq!(test.thread_manager.list_thread_ids().await.len(), 2);
    Ok(())
}
