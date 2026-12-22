//! Responses can measure a different duration than the local preflight.

use super::*;
use anyhow::Context as _;
use codex_model_provider::RemoteCompactionSupport;
use codex_protocol::models::AudioReference;
use codex_protocol::openai_models::InputModality;
use core_test_support::responses;
use core_test_support::responses::mount_response_sequence;
use pretty_assertions::assert_eq;
use test_case::test_case;
use wiremock::ResponseTemplate;

const COMBINED: &str = "The combined audio input is too large.";

fn audio_thread() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.input_modalities.push(InputModality::Audio)
        })
        .with_image_store(Arc::new(RecordingFileAttachmentStore {
            audio_duration_ms: Some(30_000),
            ..Default::default()
        }))
}

async fn submit(test: &TestCodex, ids: &[&str]) -> Result<Option<String>> {
    let mut input = vec![text("Preserve this transcript.")];
    input.extend(ids.iter().map(|id| UserInput::Audio {
        audio: AudioReference::File {
            file_id: (*id).into(),
        },
    }));
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(input))
        .await?;
    Ok(wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(done) => Some(done.error.as_ref().map(|e| e.message.clone())),
        _ => None,
    })
    .await)
}

fn accepted(id: &str) -> ResponseTemplate {
    responses::sse_response(sse(vec![
        ev_assistant_message(id, "Heard it."),
        ev_completed(id),
    ]))
}

fn rejection(message: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({
        "error": {"type": "invalid_request_error", "code": "audio_too_large", "param": "input", "message": message}
    }))
}

fn streamed_rejection(content: &str) -> ResponseTemplate {
    responses::sse_response(sse(vec![
        ev_response_created("rejected"),
        responses::ev_message_item_added("partial", content),
        json!({"type": "response.failed", "response": {
            "error": {"code": "audio_too_large", "message": COMBINED}
        }}),
    ]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn underestimated_audio_evicts_one_occurrence_per_checkpoint() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            responses::sse_response(sse(vec![
                responses::ev_reasoning_item("stale", &["Earlier reasoning"], &[]),
                ev_assistant_message("first", "Heard it."),
                ev_completed("first"),
            ])),
            rejection(COMBINED),
            streamed_rejection(""),
            accepted("fits"),
            accepted("follow-up"),
            accepted("resumed"),
        ],
    )
    .await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["old", "old", "recent"]).await?, None);
    assert_eq!(submit(&test, &["current"]).await?, None);
    test.submit_text_turn("Continue.").await?;
    let resumed = audio_thread().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 6);
    let expected: &[&[&str]] = &[
        &["old", "old", "recent"],
        &["old", "old", "recent", "current"],
        &["old", "recent", "current"],
        &["recent", "current"],
        &["recent", "current"],
        &["recent", "current"],
    ];
    for (i, (request, ids)) in requests.iter().zip(expected).enumerate() {
        assert_eq!(request.message_input_audio_file_ids("user"), *ids);
        assert!(request.body_contains_text("Preserve this transcript."));
        assert_eq!(
            request.inputs_of_type("reasoning").len(),
            usize::from(i == 1)
        );
        let window = request
            .header("x-codex-window-id")
            .context("missing window ID")?;
        assert!(
            window.ends_with([":0", ":0", ":1", ":2", ":2", ":2"][i]),
            "{i}: {window}"
        );
    }
    insta::assert_snapshot!(
        "combined_audio_retry",
        context_snapshot::format_request_history_snapshot(
            "Each combined rejection permanently evicts one historical occurrence. Follow-up and restart keep the same surviving clips.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_evictions_keep_one_current_window_hint() -> Result<()> {
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            accepted("first"),
            rejection(COMBINED),
            rejection(COMBINED),
            accepted("fits"),
        ],
    )
    .await;
    let test = audio_thread()
        .with_config(|config| config.tool_registry.history = Some(true))
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(submit(&test, &["old", "recent"]).await?, None);
    assert_eq!(submit(&test, &["current"]).await?, None);
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    for request in requests {
        let hints = request.thread_hints();
        assert_eq!(hints.len(), 1);
        let meta = request.turn_metadata_header();
        let id = meta["context_window_id"].as_str().context("window ID")?;
        assert!(
            hints[0]
                .lines()
                .any(|line| line.strip_prefix("Current context window id: ") == Some(id))
        );
    }
    Ok(())
}

#[test_case(true; "only the accepted retry survives")]
#[test_case(false; "evicted clips and the invalid replacement all stay out")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_rejection_after_preflight_reconciles_both_edits(
    accepted_retry: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            accepted("first"),
            rejection(COMBINED),
            if accepted_retry {
                accepted("fits")
            } else {
                rejection("The audio input is too long.")
            },
            accepted("resumed"),
        ],
    )
    .await;
    // Two eight-minute clips fit the local estimate, three do not.
    let builder = || {
        audio_thread().with_image_store(Arc::new(RecordingFileAttachmentStore {
            audio_duration_ms: Some(480_000),
            ..Default::default()
        }))
    };
    let test = builder().build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["old", "recent"]).await?, None);
    assert_eq!(submit(&test, &["current"]).await?.is_none(), accepted_retry);
    let resumed = builder().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;
    let requests = mock.requests();
    let after: &[&str] = if accepted_retry { &["current"] } else { &[] };
    let expected: &[&[&str]] = &[
        &["old", "recent"],
        &["recent", "current"],
        &["current"],
        after,
    ];
    assert_eq!(requests.len(), expected.len());
    for (request, expected) in requests.iter().zip(expected) {
        assert_eq!(request.message_input_audio_file_ids("user"), *expected);
    }
    Ok(())
}

#[test_case("The audio input is too long.", &["good"]; "per recording duration")]
#[test_case("The audio input is too large.", &["good"]; "per recording size")]
#[test_case("Audio size limit exceeded.", &["good", "new"]; "unknown limit")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_audio_errors_never_retry_or_drop_valid_history(
    message: &str,
    surviving: &[&str],
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![accepted("first"), rejection(message), accepted("follow-up")],
    )
    .await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    assert_eq!(submit(&test, &["good"]).await?, None);
    assert!(submit(&test, &["new"]).await?.is_some());
    assert_eq!(mock.requests().len(), 2);
    test.submit_text_turn("What did you hear?").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].message_input_audio_file_ids("user"), surviving);
    Ok(())
}

#[test_case(true; "already streamed output")]
#[test_case(false; "three unsuccessful retries")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_retries_stop_after_visible_output_or_three_evictions(partial: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut replies = vec![accepted("first")];
    if partial {
        replies.push(streamed_rejection("I heard"));
    } else {
        // A response ID and an empty item header aren't visible output.
        replies.push(streamed_rejection(""));
        replies.extend((0..3).map(|_| rejection(COMBINED)));
    }
    let before_resume = replies.len();
    replies.push(accepted("resumed"));
    let mock = mount_response_sequence(&server, replies).await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    let ids = ["a", "b", "c", "d", "e"];
    assert_eq!(submit(&test, &ids[..4]).await?, None);
    let error = submit(&test, &ids[4..])
        .await?
        .context("expected aggregate rejection")?;
    assert!(error.contains("send fewer recordings together"), "{error}");
    assert_eq!(mock.requests().len(), before_resume);
    let resumed = audio_thread().restart_with_auto_env(&server, &test).await?;
    resumed.submit_text_turn("After restart.").await?;
    let requests = mock.requests();
    for (removed, request) in requests[1..before_resume].iter().enumerate() {
        assert_eq!(request.message_input_audio_file_ids("user"), ids[removed..]);
    }
    let last = &requests[before_resume];
    let evicted = if partial { 0 } else { 3 };
    assert_eq!(last.message_input_audio_file_ids("user"), ids[evicted..]);
    let window = last
        .header("x-codex-window-id")
        .context("missing restored window ID")?;
    assert!(window.ends_with(&format!(":{evicted}")), "{window}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_audio_stays_together_until_a_later_text_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![rejection(COMBINED), rejection(COMBINED), accepted("fits")],
    )
    .await;
    let test = audio_thread().build_with_auto_env(&server).await?;
    assert!(submit(&test, &["a", "b"]).await?.is_some());
    assert_eq!(mock.requests().len(), 1);
    test.submit_text_turn("Try again.").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].message_input_audio_file_ids("user"), ["a", "b"]);
    assert_eq!(requests[1].message_input_audio_file_ids("user"), ["a", "b"]);
    assert_eq!(requests[2].message_input_audio_file_ids("user"), ["b"]);
    Ok(())
}

#[test_case(RemoteCompactionSupport::V2, false; "remote")]
#[test_case(RemoteCompactionSupport::V2, true; "remote then expired file")]
#[test_case(RemoteCompactionSupport::Unsupported, false; "local")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_limit_during_compaction_retries_the_private_prompt(
    mode: RemoteCompactionSupport,
    expire: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let remote = mode == RemoteCompactionSupport::V2;
    let summary = if remote {
        json!({"type":"response.output_item.done","item":{"type":"compaction","encrypted_content":"AUDIO_SUMMARY"}})
    } else {
        ev_assistant_message("answer", "Summary of the recordings.")
    };
    let mut replies = vec![accepted("first"), rejection(COMBINED)];
    if expire {
        replies.push(
            ResponseTemplate::new(404)
                .set_body_string("Invalid input: Unknown `file_id` in input content."),
        );
    }
    replies.extend([
        responses::sse_response(sse(vec![summary, ev_completed("compacted")])),
        accepted("after"),
    ]);
    let mock = mount_response_sequence(&server, replies).await;
    let test = audio_thread()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            config
                .model_provider
                .capabilities
                .get_or_insert_default()
                .remote_compaction = Some(mode);
        })
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(submit(&test, &["old", "new"]).await?, None);
    test.codex.submit(Op::Compact).await?;
    let done = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(done) => Some(done.clone()),
        _ => None,
    })
    .await;
    assert!(done.error.is_none(), "{done:?}");
    test.submit_text_turn("Continue.").await?;
    let requests = mock.requests();
    let after = 3 + usize::from(expire);
    assert_eq!(requests.len(), after + 1);
    assert_eq!(
        requests[1].message_input_audio_file_ids("user"),
        ["old", "new"]
    );
    assert_eq!(requests[2].message_input_audio_file_ids("user"), ["new"]);
    for request in &requests[1..after] {
        assert!(request.body_contains_text("Preserve this transcript."));
        assert_eq!(
            request.inputs_of_type("compaction_trigger").len(),
            usize::from(remote)
        );
    }
    if remote {
        let kept = if expire { "old" } else { "new" };
        assert_eq!(
            requests[after - 1].message_input_audio_file_ids("user"),
            [kept]
        );
        assert_eq!(requests[after].message_input_audio_file_ids("user"), [kept]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_retry_protects_the_active_upload_and_unsampled_tool_output() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            accepted("first"),
            responses::sse_response(sse(vec![
                responses::ev_function_call("listen", "recording", "{}"),
                ev_completed("requested"),
            ])),
            rejection(COMBINED),
            rejection(COMBINED),
            accepted("follow-up"),
        ],
    )
    .await;
    let test = audio_thread()
        .with_config(|config| {
            config.allow_persistent_dynamic_tool_updates = true;
            config
                .features
                .disable(Feature::FileBackedToolAudio)
                .expect("use inline tool audio");
        })
        .with_model_info_override("gpt-5.5", |model| model.tool_mode = Some(ToolMode::Direct))
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .replace_dynamic_tools(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: "recording".into(),
            description: "Return a recording.".into(),
            input_schema: json!({"type":"object","properties":{}}),
            output_schema: None,
            defer_loading: false,
        })])
        .await?;
    assert_eq!(submit(&test, &["old"]).await?, None);
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Compare my upload to the tool recording."),
            UserInput::Audio {
                audio: AudioReference::File {
                    file_id: "current".into(),
                },
            },
        ]))
        .await?;
    let call = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(call) => Some(call.clone()),
        _ => None,
    })
    .await;
    let wav = super::super::audio_truncation::pcm_wav_data_url(/*sample_count*/ 4_000);
    test.codex
        .submit(Op::DynamicToolResponse {
            id: call.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputAudio {
                    audio_url: wav.clone(),
                }],
                success: true,
            },
        })
        .await?;
    let done = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(done) => Some(done.clone()),
        _ => None,
    })
    .await;
    assert!(done.error.is_some());
    assert_eq!(mock.requests().len(), 4);
    test.submit_text_turn("Continue.").await?;
    let requests = mock.requests();
    assert_eq!(
        requests[2].message_input_audio_file_ids("user"),
        ["old", "current"]
    );
    assert_eq!(
        requests[3].message_input_audio_file_ids("user"),
        ["current"]
    );
    assert_eq!(
        requests[4].message_input_audio_file_ids("user"),
        ["current"]
    );
    for request in &requests[2..] {
        assert_eq!(
            request.function_call_output("listen")["output"],
            json!([{"type":"input_audio", "audio_url":wav}])
        );
    }
    Ok(())
}
