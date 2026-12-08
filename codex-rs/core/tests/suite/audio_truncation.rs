use super::audio_duration_store::TestAudioDurationStore;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use std::sync::Arc;

const TEST_WAV_SAMPLE_RATE: u32 = 8_000;

#[test]
fn audio_duration_counts_packets_beyond_the_declared_duration() {
    // WebM advertises 10 ms but has three 20 ms Opus packets. The fragmented
    // MP4 contains two initial AAC frames and four more after the header.
    let clips = include_str!("fixtures/browser-audio-urls.txt");
    let [opus, aac]: [&str; 2] = clips.lines().collect::<Vec<_>>().try_into().unwrap();
    for (clip, expected, trailer_len) in [(opus, 1_440, 0), (aac, 3_072, 86)] {
        assert_eq!(codex_utils_audio::audio_sample_count(clip), Some(expected));
        // Remove the final media byte, including the MP4's trailing index if present.
        let (mime, mut bytes) = codex_utils_audio::decode_audio(clip).unwrap();
        bytes.truncate(bytes.len() - trailer_len - 1);
        let truncated = codex_utils_audio::audio_data_url(mime, &bytes);
        assert_eq!(codex_utils_audio::audio_sample_count(&truncated), None);
    }
}

pub(super) fn pcm_wav_data_url(sample_count: u32) -> String {
    pcm_wav_data_url_at_rate(TEST_WAV_SAMPLE_RATE, sample_count)
}

pub(super) fn pcm_wav_data_url_at_rate(sample_rate: u32, sample_count: u32) -> String {
    let padding = sample_count % 2;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + sample_count + padding).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&sample_count.to_le_bytes());
    bytes.resize(
        bytes.len() + sample_count as usize + padding as usize,
        /*value*/ 0,
    );
    format!("data:audio/wav;base64,{}", BASE64_STANDARD.encode(bytes))
}

#[test_case::test_case(false; "inline")]
#[test_case::test_case(true; "file backed")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_tool_audio_exceeding_the_output_budget_is_omitted(
    file_backed: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let call_id = "audio-call";
    let tool_name = "recording";
    let responses_mock = responses::mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(call_id, "codex_app", tool_name, "{}"),
                responses::ev_completed("resp-1"),
            ]),
            sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let store = Arc::new(TestAudioDurationStore::default());
    let mut builder = test_codex()
        .with_image_store(store.clone())
        .with_config(move |config| {
            assert!(
                config
                    .features
                    .set_enabled(Feature::FileBackedToolAudio, file_backed)
                    .is_ok()
            );
        })
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.input_modalities.push(InputModality::Audio);
            model_info.truncation_policy = TruncationPolicyConfig::tokens(/*limit*/ 50);
        });
    let base_test = builder.build_with_auto_env(&server).await?;
    let dynamic_tool = DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
        name: "codex_app".to_string(),
        description: "Audio tools.".to_string(),
        tools: vec![DynamicToolNamespaceTool::Function(
            DynamicToolFunctionSpec {
                name: tool_name.to_string(),
                description: "Returns a recording.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                }),
                output_schema: None,
                defer_loading: false,
            },
        )],
    });
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![dynamic_tool],
            ..StartThreadOptions::new(base_test.config.clone())
        })
        .await?;
    let mut test = base_test;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Return a recording".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let EventMsg::DynamicToolCallRequest(request) = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::DynamicToolCallRequest(_))
    })
    .await
    else {
        unreachable!("event guard guarantees DynamicToolCallRequest");
    };
    // The four-second clip fits by itself, but the preceding text has consumed 40
    // of the 60 tokens (including the serialization allowance).
    let prefix = "note".repeat(40);
    test.codex
        .submit(Op::DynamicToolResponse {
            id: request.call_id,
            response: DynamicToolResponse {
                content_items: vec![
                    DynamicToolCallOutputContentItem::InputText {
                        text: prefix.clone(),
                    },
                    DynamicToolCallOutputContentItem::InputAudio {
                        audio_url: pcm_wav_data_url(/*sample_count*/ 32_000),
                    },
                    DynamicToolCallOutputContentItem::InputAudio {
                        audio_url: pcm_wav_data_url(/*sample_count*/ 80_000),
                    },
                ],
                success: true,
            },
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    assert!(
        store
            .tool_uploads
            .lock()
            .map_err(|_| anyhow::anyhow!("upload recorder poisoned"))?
            .is_empty(),
        "over-budget audio must be omitted before upload"
    );
    let requests = responses_mock.requests();
    assert_eq!(requests.len(), 2);
    let output = requests[1]
        .function_call_output(call_id)
        .get("output")
        .cloned()
        .expect("follow-up request should contain the dynamic tool output");
    assert_eq!(
        serde_json::from_value::<FunctionCallOutputPayload>(output)?,
        FunctionCallOutputPayload {
            body: FunctionCallOutputBody::ContentItems(vec![
                FunctionCallOutputContentItem::InputText { text: prefix },
                FunctionCallOutputContentItem::InputText {
                    text: "[omitted 2 audio items ...]".to_string(),
                },
            ]),
            success: None,
        }
    );

    Ok(())
}
