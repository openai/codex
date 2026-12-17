//! Tests transcript capture at the history-recording boundary.
#![cfg(test)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use codex_history::ResponseItemEnvelope;
use codex_protocol::protocol::TurnAbortReason;
use codex_thread_store::PersistContext;
use codex_user_input::ResolvedUserInput;
use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;
use crate::context::AudioTranscriptProvider;
use crate::session::InputQueueEntry;
use crate::session::TurnInput;
use crate::session::UserInputMetadata;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::turn_recording::Recording;
use crate::session::turn_recording::run_hooks_and_record_input_entries;

const WAV: &str =
    "data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAwF0AAIC7AAACABAAZGF0YQIAAAAAAA==";

#[tokio::test]
async fn disabled_transcriber_preserves_the_complete_raw_tool_result() {
    let (session, mut turn) = make_session_and_context().await;
    Arc::make_mut(&mut turn.config)
        .features
        .set_enabled(
            codex_features::Feature::FileBackedToolAudio,
            /*enabled*/ false,
        )
        .unwrap();
    let mut envelope = ResponseItemEnvelope::new(serde_json::from_value(json!({
        "type":"function_call_output", "call_id":"listen",
        "output":[{"type":"input_audio","audio_url":WAV}, {"type":"input_text","text":"Full caption, well beyond the single-token history allowance."}]
    })).unwrap());
    envelope
        .metadata
        .get_or_insert_default()
        .history_truncation_token_limit = Some(1);
    envelope
        .item
        .set_id(Some(codex_protocol::ResponseItemId::with_suffix(
            "item", "test",
        )));
    crate::session::Session::stamp_response_item_for_history(&mut envelope.item, &turn.sub_id);
    let prepare = async || {
        session
            .prepare_conversation_items_for_history(
                &turn,
                turn.model_info(),
                vec![envelope.clone()],
            )
            .await
            .0
    };
    let original = prepare().await;
    assert_eq!(original.as_slice(), std::slice::from_ref(&envelope));
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::with_transcriber(|_| {
            Box::pin(std::future::ready(None))
        }));
    assert_eq!(prepare().await, original);
}

fn user_input(part: ResolvedUserInput) -> TurnInput {
    TurnInput::UserInput {
        content: vec![part],
        client_id: None,
        metadata: UserInputMetadata::default(),
    }
}

fn local_clip() -> ResolvedUserInput {
    ResolvedUserInput::LocalAudio {
        path: "prompt.wav".into(),
        audio_url: Ok(WAV.into()),
    }
}

#[test_case::test_case(TurnAbortReason::Interrupted; "stop")]
#[test_case::test_case(TurnAbortReason::Replaced; "compact_or_review")]
#[tokio::test]
async fn teardown_records_accepted_siblings_without_starting_asr(reason: TurnAbortReason) {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let task = CancellationToken::new();
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::with_transcriber(|_| {
            panic!("teardown started ASR")
        }));
    session.bind_input_transcription(&turn, &task);
    let clip = json!({"type":"input_audio","audio_url":WAV});
    let job = json!({"type":"input_text","text":"Job 42 completed"});
    let standalone = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"function_call_output", "name":"listen", "output":[job,clip]
        }))
        .unwrap(),
    );
    turn.park_initial_input(vec![
        user_input(local_clip()),
        TurnInput::FunctionCallOutput {
            item: standalone,
            kind: None,
            is_steer: false,
        },
        user_input(local_clip()),
        user_input(ResolvedUserInput::text("After".into())),
    ]);
    task.cancel();
    let state = tokio::sync::Mutex::new(crate::state::TurnState::default());
    session
        .record_pending_initial_input(&turn, &state, Some(&reason))
        .await
        .unwrap();
    let history = session.clone_history().await;
    let [first, result, third, after] = history.annotated_items() else {
        panic!("expected all four inputs exactly once");
    };
    let expected =
        serde_json::to_value(session.response_item_from_user_input(&[local_clip()])).unwrap();
    for user in [first, third] {
        assert_eq!(
            serde_json::to_value(&user.item).unwrap()["content"],
            expected["content"]
        );
        assert_eq!(
            user.metadata.as_ref().unwrap().inline_audio_transcripts,
            [None]
        );
    }
    assert_eq!(
        serde_json::to_value(&result.item).unwrap()["output"],
        json!([job, clip])
    );
    assert_eq!(
        serde_json::to_value(&after.item).unwrap()["content"][0]["text"],
        "After"
    );
}

#[derive(Clone, Copy)]
enum Steer {
    Inline,
    Local,
    Injected,
    AfterFailure,
    Standalone,
}

#[test_case::test_case(Steer::Inline; "typed_inline")]
#[test_case::test_case(Steer::Local; "local_audio")]
#[test_case::test_case(Steer::Injected; "injected_user_message")]
#[test_case::test_case(Steer::AfterFailure; "earlier_transcription_failed")]
#[test_case::test_case(Steer::Standalone; "standalone_tool_result")]
#[tokio::test]
async fn cancelling_pending_asr_preserves_the_drained_batch(steer: Steer) {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let task = CancellationToken::new();
    let stopping = task.clone();
    let calls = Arc::new(AtomicUsize::default());
    let attempts = Arc::clone(&calls);
    let failed_first = matches!(steer, Steer::AfterFailure);
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::with_transcriber(move |_| {
            let task = stopping.clone();
            let attempts = Arc::clone(&attempts);
            let resolve: AudioTranscriber = Box::new(move |clips, _| {
                assert_eq!(clips.len(), 1);
                if attempts.fetch_add(/*val*/ 1, Ordering::Relaxed) == 0 && failed_first {
                    return Box::pin(std::future::ready(()));
                }
                task.cancel();
                Box::pin(std::future::pending())
            });
            Box::pin(std::future::ready(Some(resolve)))
        }));
    session.bind_input_transcription(&turn, &task);
    let audio = ResolvedUserInput::Audio {
        audio: Arc::new(AudioReference::Inline {
            audio_url: WAV.into(),
        }),
    };
    let mut inputs = vec![InputQueueEntry::from(user_input(ResolvedUserInput::text(
        "Before".into(),
    )))];
    if failed_first {
        inputs.push(user_input(local_clip()).into());
    }
    let clip = json!({"type":"input_audio","audio_url":WAV});
    let job = json!({"type":"input_text","text":"Job 42 completed"});
    let pending = match steer {
        Steer::Inline | Steer::AfterFailure => user_input(audio),
        Steer::Local => user_input(local_clip()),
        Steer::Injected => TurnInput::ResponseItem(ResponseItemEnvelope::new(
            session.response_item_from_user_input(&[audio]),
        )),
        Steer::Standalone => TurnInput::FunctionCallOutput {
            item: ResponseItemEnvelope::new(
                serde_json::from_value(
                    json!({"type":"function_call_output", "name":"listen", "output":[job,clip]}),
                )
                .unwrap(),
            ),
            kind: None,
            is_steer: true,
        },
    };
    inputs.push(pending.into());
    inputs.push(user_input(ResolvedUserInput::text("After".into())).into());
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        run_hooks_and_record_input_entries(
            &session,
            &turn,
            turn.model_info(),
            /*initial_input*/ None,
            &inputs,
            Recording::Live(PersistContext::SteeredUserInput),
        ),
    )
    .await
    .expect("ASR must stop with the task");
    if failed_first {
        assert!(result.unwrap_err().to_string().contains("incomplete batch"));
    } else {
        result.unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1 + usize::from(failed_first));
    let history = session.clone_history().await;
    let [before, recording, after] = history.annotated_items() else {
        panic!("expected all three accepted inputs exactly once");
    };
    assert_eq!(
        serde_json::to_value(&before.item).unwrap()["content"][0]["text"],
        "Before"
    );
    let saved = serde_json::to_value(&recording.item).unwrap();
    if matches!(steer, Steer::Standalone) {
        assert_eq!(saved["output"], json!([job, clip]));
    } else if matches!(steer, Steer::Local) {
        let expected =
            serde_json::to_value(session.response_item_from_user_input(&[local_clip()])).unwrap();
        assert_eq!(saved["content"], expected["content"]);
    } else {
        assert_eq!(saved["content"], json!([clip]));
    }
    assert_eq!(
        recording
            .metadata
            .as_ref()
            .unwrap()
            .inline_audio_transcripts,
        [None]
    );
    assert_eq!(
        serde_json::to_value(&after.item).unwrap()["content"][0]["text"],
        "After"
    );
}

#[test_case::test_case(true; "during_provider_setup")]
#[test_case::test_case(false; "during_second_clip")]
#[tokio::test]
async fn interrupt_during_transcription_keeps_the_completed_tool_result(during_setup: bool) {
    let (session, mut turn) = make_session_and_context().await;
    Arc::make_mut(&mut turn.config)
        .features
        .set_enabled(
            codex_features::Feature::FileBackedToolAudio,
            /*enabled*/ false,
        )
        .unwrap();
    let step = StepContext::for_test(Arc::new(turn));
    let tools = step.turn_cancellation.child_token();
    let pending = CancellationToken::new();
    let started = pending.clone();
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::with_transcriber(move |_| {
            if during_setup {
                started.cancel();
                return Box::pin(std::future::pending());
            }
            let started = started.clone();
            let resolve: AudioTranscriber = Box::new(move |clips, slots| {
                assert_eq!(clips.len(), 3);
                slots[0] = Some("First recording".into());
                started.cancel();
                Box::pin(std::future::pending())
            });
            Box::pin(std::future::ready(Some(resolve)))
        }));
    let job = json!({"type":"input_text", "text":"Job 42 completed"});
    let clip = json!({"type":"input_audio", "audio_url":WAV});
    let output = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"function_call_output", "call_id":"listen", "output":[job, clip, clip, clip]
        }))
        .unwrap(),
    );
    let record = session.record_step_items(&step, vec![output], &tools);
    let interrupt = async {
        pending.cancelled().await;
        tools.cancel();
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(record, interrupt);
    })
    .await
    .expect("cancellation must release the completed result");
    assert!(!step.turn_cancellation.is_cancelled());
    let history = session.clone_history().await;
    let result = history.annotated_items().last().unwrap();
    let saved = serde_json::to_value(&result.item).unwrap();
    assert_eq!(saved["call_id"], "listen");
    let notice = json!({"type":"input_text","text":OMITTED_AUDIO});
    let transcripts = result
        .metadata
        .as_ref()
        .map(|metadata| metadata.inline_audio_transcripts.as_slice())
        .unwrap_or_default();
    if during_setup {
        assert_eq!(saved["output"], json!([job, notice]));
        assert!(transcripts.is_empty());
    } else {
        assert_eq!(saved["output"], json!([job, clip, notice]));
        assert_eq!(transcripts, [Some("First recording".into())]);
    }
}

#[tokio::test]
async fn cancelled_step_still_recovers_preloaded_tool_audio() {
    let (session, mut turn) = make_session_and_context().await;
    Arc::make_mut(&mut turn.config)
        .features
        .enable(codex_features::Feature::FileBackedToolAudio)
        .unwrap();
    let step = StepContext::for_test(Arc::new(turn));
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::new(|file| {
            assert_eq!(file, "file_cached");
            Some("Cached speech.".into())
        }));
    let clip = json!({"type":"input_audio","file_id":"file_cached"});
    let mut result = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"function_call_output", "call_id":"listen", "output":[clip]
        }))
        .unwrap(),
    );
    result
        .metadata
        .get_or_insert_default()
        .history_truncation_token_limit = Some(50_000);
    step.turn_cancellation.cancel();
    session
        .record_step_items(&step, vec![result], &step.turn_cancellation)
        .await;
    let history = session.clone_history().await;
    let saved = history.annotated_items().last().unwrap();
    assert_eq!(
        serde_json::to_value(&saved.item).unwrap()["output"],
        json!([clip])
    );
    assert_eq!(
        saved.metadata.as_ref().unwrap().file_audio_transcripts,
        BTreeMap::from([("file_cached".into(), "Cached speech.".into())])
    );
}

#[tokio::test]
async fn a_file_cache_preserves_mixed_user_audio_and_marks_the_evidence_gap() {
    use codex_guardian_context::AudioTranscript;

    let (session, turn) = make_session_and_context().await;
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::new(|file| {
            assert_eq!(file, "file_cached");
            Some("Cached speech.".into())
        }));
    let file = AudioReference::File {
        file_id: "file_cached".into(),
    };
    let clip = AudioReference::Inline {
        audio_url: WAV.into(),
    };
    for refs in [[&file, &clip], [&clip, &file]] {
        let input = refs.map(|audio| ResolvedUserInput::Audio {
            audio: Arc::new(audio.clone()),
        });
        session
            .record_user_prompt_and_emit_turn_item(
                &turn,
                turn.model_info(),
                &input,
                /*client_id*/ None,
                UserInputMetadata::default(),
                PersistContext::TurnStart,
            )
            .await
            .unwrap();
        let history = session.clone_history().await;
        let user = history.annotated_items().last().unwrap();
        assert_eq!(user.item.audio_references().collect::<Vec<_>>(), refs);
        let snapshot = history.conversation_history_snapshot();
        let speech = snapshot
            .audio_transcripts_for(&user.item, user.metadata.as_ref())
            .map(|entry| match entry {
                AudioTranscript::UserInput { text, .. } => Some(text),
                AudioTranscript::UnavailableUserInput { .. } => None,
                _ => panic!("expected user audio evidence"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            speech,
            refs.map(|audio| (audio == &file).then_some("Cached speech."))
        );
    }
}

#[tokio::test]
async fn a_file_cache_leaves_inline_only_user_prompts_alone() {
    let (session, turn) = make_session_and_context().await;
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::new(|_| {
            panic!("no file to look up")
        }));
    let recording = Arc::new(AudioReference::Inline {
        audio_url: WAV.into(),
    });
    session
        .record_user_prompt_and_emit_turn_item(
            &turn,
            turn.model_info(),
            &[ResolvedUserInput::Audio {
                audio: Arc::clone(&recording),
            }],
            /*client_id*/ None,
            UserInputMetadata::default(),
            PersistContext::TurnStart,
        )
        .await
        .unwrap();
    let history = session.clone_history().await;
    let user = history
        .annotated_items()
        .iter()
        .find(|entry| entry.item.is_user_message())
        .unwrap();
    assert_eq!(
        user.item.audio_references().collect::<Vec<_>>(),
        [recording.as_ref()]
    );
    assert!(
        user.metadata
            .as_ref()
            .is_none_or(|meta| meta.inline_audio_transcripts.is_empty())
    );
}

#[test]
fn requires_every_non_rejected_user_audio_transcript() {
    let mut envelope = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_audio", "file_id": "file-missing"}],
        }))
        .unwrap(),
    );
    let provider = AudioTranscriptProvider::new(|_| None);
    let error = capture_user_audio(&provider, &mut envelope, &BTreeSet::new()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "audio transcript provider returned an incomplete batch"
    );
}

#[test_case::test_case(false; "inline")]
#[test_case::test_case(true; "first_upload_falls_back_to_inline")]
#[tokio::test]
async fn provider_gets_only_the_valid_admitted_bytes_in_order(fallback: bool) {
    use codex_attachment_store::AttachmentStore;
    use codex_attachment_store::AttachmentStoreError;
    use codex_attachment_store::AttachmentStoreErrorKind;
    use codex_attachment_store::InlineAttachmentStore;
    use codex_attachment_store::ResolveFuture;
    use codex_attachment_store::ResolveRequest;
    use codex_attachment_store::UploadContent;
    use codex_attachment_store::UploadFuture;
    use codex_attachment_store::UploadRequest;

    struct FailingFirstUpload;

    impl AttachmentStore for FailingFirstUpload {
        fn upload(&self, request: UploadRequest) -> UploadFuture<'_> {
            if let UploadContent::ToolAudio { data, .. } = &request.content
                && data.last() == Some(&0)
            {
                return Box::pin(std::future::ready(Err(AttachmentStoreError::new(
                    AttachmentStoreErrorKind::Backend,
                    "upload failed",
                ))));
            }
            InlineAttachmentStore.upload(request)
        }

        fn resolve<'a>(&'a self, request: ResolveRequest<'a>) -> ResolveFuture<'a> {
            InlineAttachmentStore.resolve(request)
        }
    }

    let (mut session, mut turn) = make_session_and_context().await;
    Arc::make_mut(&mut turn.config)
        .features
        .set_enabled(Feature::FileBackedToolAudio, fallback)
        .unwrap();
    if fallback {
        session.services.image_store = Arc::new(FailingFirstUpload);
    }
    let clip = json!({"type":"input_audio","audio_url":WAV});
    let second = WAV.replace("AAAAAA==", "AAAAAQ==");
    let second_clip = json!({"type":"input_audio","audio_url":second});
    let clip_tokens =
        codex_utils_audio::estimate_tool_audio_tokens_without_cache(&AudioReference::Inline {
            audio_url: WAV.into(),
        });
    let mut item = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"custom_tool_call_output", "call_id":"listen",
            "output":[clip,second_clip,clip]
        }))
        .unwrap(),
    );
    item.metadata
        .get_or_insert_default()
        .history_truncation_token_limit = Some(2 * clip_tokens);
    session
        .services
        .thread_extension_data
        .insert(AudioTranscriptProvider::with_transcriber(move |_| {
            let resolve: AudioTranscriber = Box::new(move |recordings, slots| {
                assert_eq!(recordings.len(), if fallback { 1 } else { 2 });
                assert_eq!(recordings[0].mime, "audio/wav");
                for (recording, slot) in recordings.iter().zip(slots) {
                    *slot = Some(match recording.bytes.last() {
                        Some(0) => "first".into(),
                        Some(1) => "second".into(),
                        _ => panic!("unexpected recording"),
                    });
                }
                Box::pin(std::future::ready(()))
            });
            Box::pin(std::future::ready(Some(resolve)))
        }));
    let (items, _) = session
        .prepare_conversation_items_for_history(&turn, turn.model_info(), vec![item])
        .await;
    let saved = &items[0];
    let recordings = saved.item.audio_references().cloned().collect::<Vec<_>>();
    let transcripts = &saved.metadata.as_ref().unwrap().inline_audio_transcripts;
    let first = AudioReference::Inline {
        audio_url: WAV.into(),
    };
    let second = AudioReference::Inline { audio_url: second };
    if fallback {
        assert_eq!(recordings, [second]);
        assert_eq!(transcripts, &[Some("second".into())]);
    } else {
        assert_eq!(recordings, [first, second]);
        assert_eq!(transcripts, &[Some("first".into()), Some("second".into())]);
    }
}

#[test]
fn inline_tool_failure_keeps_siblings_and_independent_transcripts_in_order() {
    let first = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AA=="});
    let failed = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AQ=="});
    let later = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,Ag=="});
    let caption = json!({"type":"input_text","text":"Recording"});
    let unsupported = json!({"type":"input_audio","file_id":"file_unknown"});
    let mut envelope = ResponseItemEnvelope::new(serde_json::from_value(json!({
        "type":"custom_tool_call_output", "call_id":"listen", "output":[first, failed, caption, unsupported, later]
    })).unwrap());
    // Exceeds the review-time limit of 1,000 tokens for a single entry.
    let full: Arc<str> = "a".repeat(5_000).into();
    capture_tool_audio(
        &AudioTranscriptProvider::new(|_| None),
        &mut envelope,
        BTreeMap::from([(0, Arc::clone(&full)), (4, "Second recording".into())]),
    );

    assert_eq!(
        serde_json::to_value(envelope.item).unwrap()["output"],
        json!([first, caption, later, {"type":"input_text","text":OMITTED_AUDIO}])
    );
    assert_eq!(
        envelope.metadata.unwrap().inline_audio_transcripts,
        vec![Some(full), Some("Second recording".into())]
    );
}

#[test]
fn transcript_storage_limit_reserves_space_for_later_recordings() {
    let caption = json!({"type":"input_text","text":"Clip caption"});
    let speech = json!({"type":"input_audio","file_id":"file_speech"});
    let long_clip = json!({"type":"input_audio","file_id":"file_long"});
    let later_clip = json!({"type":"input_audio","file_id":"file_later"});
    let silence = json!({"type":"input_audio","file_id":"file_silence"});
    let mut envelope = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"function_call_output",
            "call_id":"recording",
            "output":[
                {"type":"input_audio","file_id":"file_missing"},
                speech,
                long_clip,
                {"type":"input_audio","audio_url":"data:audio/wav;base64,AAAA"},
                caption,
                later_clip,
                silence
            ]
        }))
        .unwrap(),
    );
    let transcript: Arc<str> = "a".repeat(2_400).into();
    let short_transcript = Arc::clone(&transcript);
    let long_transcript: Arc<str> = "b".repeat(MAX_TOOL_TRANSCRIPT_BYTES).into();
    let provider = AudioTranscriptProvider::new(move |file_id| match file_id {
        "file_speech" => Some(Arc::clone(&short_transcript)),
        "file_long" => Some(Arc::clone(&long_transcript)),
        "file_later" => Some("Later evidence.".into()),
        "file_silence" => Some("".into()),
        _ => None,
    });

    capture_tool_audio(&provider, &mut envelope, BTreeMap::new());

    assert_eq!(
        serde_json::to_value(envelope.item).unwrap()["output"],
        json!([
            speech,
            long_clip,
            caption,
            later_clip,
            silence,
            {"type":"input_text", "text": OMITTED_AUDIO},
        ])
    );
    let metadata = envelope.metadata.unwrap();
    assert!(metadata.omitted_tool_audio_transcripts.is_empty());
    let transcripts = metadata.file_audio_transcripts;
    assert_eq!(transcripts.len(), 4);
    assert_eq!(transcripts["file_speech"], transcript);
    assert!(transcripts["file_long"].contains('…'));
    assert_eq!(&*transcripts["file_later"], "Later evidence.");
    assert!(transcripts["file_silence"].is_empty());
    assert!(
        transcripts.values().map(|text| text.len()).sum::<usize>() <= MAX_TOOL_TRANSCRIPT_BYTES
    );
}

#[test]
fn code_mode_reports_omission_when_only_the_header_remains() {
    let header = "Script completed\nWall time 0.1 seconds\nOutput:\n";
    let recording = json!({"type":"input_audio","file_id":"file_speech"});
    let mut envelope = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"custom_tool_call_output",
            "call_id":"recording",
            "output":[{"type":"input_text","text":header}, recording],
        }))
        .unwrap(),
    );

    capture_tool_audio(
        &AudioTranscriptProvider::new(|_| None),
        &mut envelope,
        BTreeMap::new(),
    );

    assert_eq!(
        serde_json::to_value(envelope.item).unwrap()["output"],
        json!([
            {"type":"input_text","text":header},
            {"type":"input_text","text":OMITTED_AUDIO},
        ])
    );
}

#[test]
fn standalone_tool_audio_survives_a_transcript_cache_miss() {
    let output = json!([
        {"type":"input_audio","audio_url":WAV},
        {"type":"input_audio","file_id":"file_speech"}
    ]);
    let mut envelope = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type":"function_call_output",
            "name":"recording",
            "output":output,
        }))
        .unwrap(),
    );
    let mut unavailable = envelope.clone();

    capture_tool_audio(
        &AudioTranscriptProvider::new(|_| Some("Recorded speech.".into())),
        &mut envelope,
        BTreeMap::new(),
    );
    capture_tool_audio(
        &AudioTranscriptProvider::new(|_| None),
        &mut unavailable,
        BTreeMap::new(),
    );

    let metadata = envelope.metadata.unwrap();
    assert_eq!(metadata.inline_audio_transcripts, [None]);
    assert_eq!(
        metadata.file_audio_transcripts,
        BTreeMap::from([("file_speech".to_owned(), "Recorded speech.".into())])
    );
    assert_eq!(
        serde_json::to_value(envelope.item).unwrap()["output"],
        output
    );
    assert_eq!(
        serde_json::to_value(unavailable.item).unwrap()["output"],
        output
    );
    assert!(
        unavailable
            .metadata
            .unwrap()
            .file_audio_transcripts
            .is_empty()
    );
}
