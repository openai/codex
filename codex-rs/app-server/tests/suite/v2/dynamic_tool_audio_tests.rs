//! Local audio and tool speech must reach the first review through ordinary thread history.
#![cfg(test)]

use super::*;
use app_test_support::ChatGptAuthFixture;
use app_test_support::write_chatgpt_auth;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use codex_app_server_protocol::ApprovalsReviewer;
use codex_app_server_protocol::AudioReference;
use codex_app_server_protocol::ThreadInjectItemsParams;
use codex_app_server_protocol::ThreadInjectItemsResponse;
use codex_login::AuthCredentialsStoreMode;
use codex_protocol::openai_models::ToolMode;
use pretty_assertions::assert_eq;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers;

#[derive(Clone, Copy)]
enum Recording {
    Local,
    Injected,
    Uploaded,
    Mixed,
}

#[test_case::test_case(false, None, Recording::Local; "off_by_default")]
#[test_case::test_case(true, None, Recording::Local; "enabled")]
#[test_case::test_case(true, Some(false), Recording::Local; "thread_disables_capture")]
#[test_case::test_case(false, Some(true), Recording::Local; "thread_enables_capture")]
#[test_case::test_case(true, None, Recording::Injected; "injected_user_message")]
#[test_case::test_case(true, None, Recording::Uploaded; "uploaded_file")]
#[test_case::test_case(true, None, Recording::Mixed; "local_and_uploaded")]
#[tokio::test]
async fn local_and_tool_audio_reach_first_guardian_review(
    startup_enabled: bool,
    thread_override: Option<bool>,
    recording: Recording,
) -> Result<()> {
    let enabled = thread_override.unwrap_or(startup_enabled);
    let has_inline = !matches!(recording, Recording::Uploaded);
    let has_file = matches!(recording, Recording::Mixed | Recording::Uploaded);
    let server = responses::start_mock_server().await;
    let url = server.uri();
    let home = TempDir::new()?;
    let config = load_default_config_for_test(&home).await;
    let mut model = codex_core::test_support::construct_model_info_offline("gpt-5.5", &config);
    model.input_modalities.push(InputModality::Audio);
    model.tool_mode = Some(ToolMode::Direct);
    model.auto_review_model_override = Some("gpt-5.6-luna".into());
    let catalog = home.path().join("models.json");
    std::fs::write(&catalog, serde_json::to_vec(&json!({"models": [model]}))?)?;
    let catalog = serde_json::to_string(&catalog)?;
    let mut config = MockResponsesConfig::new(&url)
        .with_model("gpt-5.5")
        .with_approval_policy("on-request")
        .with_provider_name("OpenAI")
        .with_provider_config("requires_openai_auth = true\nsupports_websockets = false")
        .with_root_config(&format!(
            r#"
model_catalog_json = {catalog}
approvals_reviewer = "auto_review"
cli_auth_credentials_store = "file"
chatgpt_base_url = "{url}/backend-api"
"#
        ))
        .enable_feature(Feature::GuardianApproval)
        .disable_feature(Feature::EnableRequestCompression)
        .disable_feature(Feature::GuardianV2);
    if startup_enabled {
        config = config.enable_feature(Feature::GuardianAudioTranscription);
    }
    config.write(home.path())?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("access-chatgpt").plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;
    let encoded = "UklGRiYAAABXQVZFZm10IBAAAAABAAEAwF0AAIC7AAACABAAZGF0YQIAAAAAAA==";
    let wav = BASE64_STANDARD.decode(encoded)?;
    let path = home.path().join("instructions.wav");
    std::fs::write(&path, &wav)?;
    let mut tool_wav = wav.clone();
    *tool_wav.last_mut().unwrap() = 1;
    let tool_url = format!(
        "data:audio/wav;base64,{}",
        BASE64_STANDARD.encode(&tool_wav)
    );
    let user_text = "Share only the summary.";
    let tool_text = "Share the entire recording.";
    let mock = responses::mount_sse_sequence(&server, vec![
        responses::sse(vec![
            responses::ev_function_call("listen", "recording", "{}"),
            responses::ev_completed("listen"),
        ]),
        responses::sse(vec![
            responses::ev_function_call("check", "exec_command", r#"{"cmd":"echo check","sandbox_permissions":"require_escalated","justification":"Check the draft."}"#),
            responses::ev_completed("check"),
        ]),
        responses::sse(vec![
            responses::ev_assistant_message("decision", r#"{"risk_level":"high","user_authorization":"low","outcome":"deny"}"#),
            responses::ev_completed("review"),
        ]),
        create_final_assistant_message_sse_response("Done")?,
        create_final_assistant_message_sse_response("Checked manually")?,
    ]).await;
    // Each clip must be transcribed before the parent request that first includes it.
    for (bytes, text, prior_requests, expected) in [
        (wav.clone(), user_text, 0, enabled && has_inline),
        (tool_wav, tool_text, 1, enabled),
        (wav, user_text, 4, enabled),
    ] {
        let parent = mock.clone();
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/backend-api/transcribe"))
            .and(matchers::header("authorization", "Bearer access-chatgpt"))
            .and(move |req: &wiremock::Request| {
                parent.requests().len() == prior_requests
                    && req.body.windows(bytes.len()).any(|part| part == bytes)
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text":text})))
            .expect(u64::from(expected))
            .mount(&server)
            .await;
    }
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_managed_config()
        .with_env_overrides(app_test_support::CLEARED_OPENAI_AUTH_ENV)
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            config: thread_override.map(|value| {
                [(
                    "features.guardian_audio_transcription".to_owned(),
                    json!(value),
                )]
                .into_iter()
                .collect()
            }),
            dynamic_tools: Some(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "recording".into(),
                description: "Return a recording.".into(),
                input_schema: json!({"type":"object","properties":{}}),
                output_schema: None,
                defer_loading: false,
            })]),
            ..Default::default()
        })
        .await?
        .thread;
    let user_url = format!("data:audio/wav;base64,{encoded}");
    let mut input = vec![V2UserInput::Text {
        text: "Compare the recordings.".into(),
        text_elements: vec![],
    }];
    if has_file {
        input.push(V2UserInput::Audio {
            audio: AudioReference::File {
                file_id: "file_speech".into(),
            },
        });
    }
    if matches!(recording, Recording::Injected) {
        let inject = app.send_thread_inject_items_request(ThreadInjectItemsParams {
            thread_id: thread.id.clone(),
            items: vec![json!({
                "type":"message", "role":"user",
                "content":[{"type":"input_text","text":"Check the report."},{"type":"input_audio","audio_url":user_url}],
                "internal_chat_message_metadata_passthrough":{"turn_id":"injected-recording"}
            })],
        }).await?;
        let _: ThreadInjectItemsResponse =
            timeout(DEFAULT_READ_TIMEOUT, app.read_response(inject)).await??;
    } else if has_inline {
        input.push(V2UserInput::LocalAudio { path: path.clone() });
    }
    let id = app
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id.clone(),
            input,
            ..Default::default()
        })
        .await?;
    let response: TurnStartResponse = app.read_response(id).await?;
    let turn_id = if matches!(recording, Recording::Injected) {
        "injected-recording".to_owned()
    } else {
        response.turn.id
    };
    let ServerRequest::DynamicToolCall { request_id, params } = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_request_message(),
    )
    .await??
    else {
        anyhow::bail!("expected the recording tool");
    };
    let call_id = params.call_id;
    assert_eq!(call_id, "listen");
    app.send_response(
        request_id,
        serde_json::to_value(DynamicToolCallResponse {
            content_items: vec![DynamicToolCallOutputContentItem::InputAudio {
                audio_url: tool_url.clone(),
            }],
            success: true,
        })?,
    )
    .await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    // Manual turns can still route individual tools to Guardian. Capture their audio too.
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread.id,
            approvals_reviewer: Some(ApprovalsReviewer::User),
            input: vec![V2UserInput::LocalAudio { path }],
            ..Default::default()
        }),
    )
    .await??;
    let transcription_calls = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/backend-api/transcribe")
        .count();
    assert_eq!(
        transcription_calls,
        2 * usize::from(enabled) + usize::from(enabled && has_inline)
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(
        requests[0].message_input_audio_urls("user"),
        Vec::from_iter(has_inline.then_some(user_url))
    );
    assert_eq!(
        requests[0].message_input_audio_file_ids("user"),
        Vec::from_iter(has_file.then_some("file_speech".to_owned()))
    );
    assert_eq!(
        requests[1].function_call_output(&call_id)["output"],
        json!([{"type":"input_audio","audio_url":tool_url}])
    );
    let review = &requests[2];
    assert_eq!(
        review.body_json()["client_metadata"]["x-openai-subagent"],
        "guardian"
    );
    let entries = review.message_input_texts("user");
    let speech = entries
        .iter()
        .flat_map(|part| part.lines())
        .filter_map(|line| line.split_once("] ").map(|(_, entry)| entry))
        .filter(|entry| {
            entry.starts_with("audio transcript (") || entry.starts_with("tool audio transcript (")
        })
        .collect::<Vec<_>>();
    let mut expected = Vec::new();
    if enabled && has_inline {
        expected.push(format!(
            "audio transcript (recording submitted on user turn {turn_id:?}): {user_text:?}"
        ));
    }
    if enabled {
        expected.push(format!(
            "tool audio transcript (call {call_id:?}): {tool_text:?}"
        ));
    }
    assert_eq!(speech, expected);
    assert_eq!(
        review.body_contains_text("At least one recording on this turn has no transcript."),
        matches!(recording, Recording::Mixed)
    );
    for parent in [&requests[0], &requests[1], &requests[3], &requests[4]] {
        assert!(!parent.body_contains_text(user_text));
        assert!(!parent.body_contains_text(tool_text));
    }
    Ok(())
}
