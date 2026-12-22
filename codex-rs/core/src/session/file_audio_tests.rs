//! Checks history estimates with and without trusted file-audio durations.
#![cfg(test)]

use super::*;
use crate::context_manager::ContextManager;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_thread_context_ids_test_support::thread_context_ids;
use codex_utils_output_truncation::TruncationPolicy;
use pretty_assertions::assert_eq;

#[test]
fn history_sums_measured_and_unknown_file_audio() {
    let mut history = ContextManager::new(thread_context_ids(), /*retention*/ None);
    let item = ResponseInputItem::Message {
        role: "user".to_string(),
        content: ["short", "unknown"]
            .map(|file_id| ContentItem::InputAudio {
                audio: AudioReference::File {
                    file_id: file_id.into(),
                },
            })
            .into(),
        phase: None,
    };
    history.record_items(
        [&ResponseItem::from(item)],
        TruncationPolicy::Tokens(10_000),
    );
    let base = BaseInstructions {
        text: String::new(),
        provenance: None,
    };
    assert_eq!(
        history.estimate_token_count_with_base_instructions(&base),
        Some(24_000)
    );
    history.file_audio_durations = Arc::new(FileAudioDurations(BTreeMap::from([(
        "short".into(),
        Duration::from_secs(30),
    )])));
    assert_eq!(
        history.estimate_token_count_with_base_instructions(&base),
        Some(12_300)
    );
    assert_eq!(
        history.estimated_tokens_since_last_usage(/*use_file_image_dimensions*/ false),
        12_300
    );
}

#[test]
fn decoded_audio_budget_combines_messages_and_custom_tool_parts() {
    use serde_json::json;

    let mut first = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type": "custom_tool_call_output", "call_id": "tool", "output": [
                {"type": "input_audio", "file_id": "old"},
                {"type": "input_text", "text": "transcript"},
                {"type": "input_audio", "file_id": "recent"}
            ]
        }))
        .unwrap(),
    );
    let metadata = first.metadata.get_or_insert_default();
    metadata
        .file_audio_transcripts
        .insert("old".to_string(), "private evidence".into());
    metadata
        .omitted_tool_audio_transcripts
        .insert("recent".to_string());
    let message = ResponseItemEnvelope::new(
        serde_json::from_value(json!({
            "type": "message", "role": "user", "content": [{"type":"input_audio","file_id":"user"}]
        }))
        .unwrap(),
    );
    let mut items = vec![first, message];
    // At 24 kHz, 1,398.101333 seconds round up to exactly 33,554,432 samples.
    let mut durations = FileAudioDurations(BTreeMap::from([
        ("old".to_owned(), Duration::from_secs(1)),
        ("recent".to_owned(), Duration::from_secs(600)),
        ("user".to_owned(), Duration::from_micros(797_101_333)),
    ]));
    let original = items.clone();
    crate::compact_audio::trim_request(&mut items, &durations);
    assert_eq!(items, original);

    durations
        .0
        .insert("user".into(), Duration::from_micros(797_101_334));
    crate::compact_audio::trim_request(&mut items, &durations);
    let mut expected = original;
    let ResponseItem::CustomToolCallOutput { output, .. } = &mut expected[0].item else {
        unreachable!();
    };
    output.content_items_mut().unwrap().remove(0);
    expected[0]
        .metadata
        .as_mut()
        .unwrap()
        .file_audio_transcripts
        .clear();
    assert_eq!(items, expected);
}

#[test]
fn transient_upload_failure_retains_inline_audio_but_invalid_attachments_are_omitted() {
    use codex_attachment_store::AttachmentStoreError;
    use codex_attachment_store::AttachmentStoreErrorKind;
    use serde_json::json;
    for (kind, expected) in [
        (
            AttachmentStoreErrorKind::Backend,
            json!({"type":"input_audio", "audio_url":"data:audio/wav;base64,QQ=="}),
        ),
        (
            AttachmentStoreErrorKind::InvalidAttachment,
            json!({"type":"input_text", "text":"audio content omitted because the attachment store rejected the clip"}),
        ),
    ] {
        let result = Err(AttachmentStoreError::new(kind, "upload failed"));
        let part = tool_audio_after_upload(
            result,
            "audio/wav",
            "data:audio/x-wav;base64,QQ==".into(),
            &mut None,
        );
        assert_eq!(serde_json::to_value(part).unwrap(), expected);
    }
}

async fn prepared_tool_output(
    parts: serde_json::Value,
    metadata: codex_history::CodexHarnessMetadata,
    limit: usize,
) -> serde_json::Value {
    let mut item = ResponseItemEnvelope {
        item: serde_json::from_value(
            serde_json::json!({"type":"function_call_output","call_id":"clip","output":parts}),
        )
        .unwrap(),
        metadata: Some(metadata),
    };
    prepare_new_item(
        &mut item,
        Some(&codex_attachment_store::InlineAttachmentStore),
        "thread",
        /*ephemeral*/ false,
        limit,
    )
    .await;
    let metadata = item.metadata.unwrap();
    assert!(!metadata.producer_bounded_tool_audio);
    assert!(metadata.tool_audio_budget_applied);
    assert_eq!(
        serde_json::to_value(&metadata).unwrap()["tool_audio_budget_applied"],
        true
    );
    serde_json::to_value(item.item).unwrap()["output"].take()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn producer_bounded_audio_keeps_the_same_parts_as_inline_history() {
    use codex_history::CodexHarnessMetadata;
    use serde_json::json;
    let clip = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAwF0AAIC7AAACABAAZGF0YQIAAAAAAA=="});
    let caption = json!({"type":"input_text","text":"caption ".repeat(100)});
    let policy = TruncationPolicy::Tokens(20);
    let limit = codex_utils_output_truncation::with_serialization_allowance(policy).token_budget();
    let malformed = json!({"type":"input_audio","audio_url":format!("data:audio/wav;base64,{}", "!".repeat(8192))});
    for (parts, keep_clip) in [
        (json!([malformed, clip]), true),
        (json!([{"type":"input_audio","audio_url":""}, clip]), true),
        (json!([clip, caption]), true),
        (json!([caption, clip]), false),
    ] {
        let mut inline = serde_json::from_value(
            json!({"type":"function_call_output","call_id":"clip","output":parts}),
        )
        .unwrap();
        codex_utils_audio::prepare_response_items(std::slice::from_mut(&mut inline));
        let mut history = ContextManager::new(thread_context_ids(), /*retention*/ None);
        history.record_items([&inline], policy);
        let expected =
            serde_json::to_value(history.raw_items().last().unwrap()).unwrap()["output"].take();
        assert_eq!(expected.as_array().unwrap().contains(&clip), keep_clip);
        let metadata = CodexHarnessMetadata {
            producer_bounded_tool_audio: true,
            ..Default::default()
        };
        assert_eq!(prepared_tool_output(parts, metadata, limit).await, expected);
    }
}

/// Transcript capture preserves an admitted clip and caption even when a short
/// sibling is missing its transcript and the Code Mode result is already bounded.
#[tokio::test]
async fn producer_bounded_audio_keeps_siblings_after_a_transcript_miss() {
    use codex_history::CodexHarnessMetadata;
    use serde_json::json;

    use crate::context::AudioTranscriptProvider;
    use crate::session::audio_transcript_capture::capture_tool_audio;

    let first = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRiYAAABXQVZFZm10IBAAAAABAAEAwF0AAIC7AAACABAAZGF0YQIAAAAAAA=="});
    let healthy = json!({"type":"input_audio","file_id":"file_healthy_clip"});
    let caption = json!({"type":"input_text","text":"Second clip."});
    let mut envelope = ResponseItemEnvelope {
        item: serde_json::from_value(json!({
            "type": "custom_tool_call_output",
            "call_id": "code-mode",
            "output": [first, healthy, caption],
        }))
        .unwrap(),
        metadata: Some(CodexHarnessMetadata {
            producer_bounded_tool_audio: true,
            ..Default::default()
        }),
    };
    let provider = AudioTranscriptProvider::new(|file_id| {
        (file_id == "file_healthy_clip").then(|| Arc::from("Healthy recording."))
    });

    prepare_new_item(
        &mut envelope,
        Some(&codex_attachment_store::InlineAttachmentStore),
        "thread",
        /*ephemeral*/ false,
        /*default_token_limit*/ 24_000,
    )
    .await;
    assert_eq!(
        serde_json::to_value(&envelope.item).unwrap()["output"],
        json!([first, healthy, caption])
    );
    capture_tool_audio(&provider, &mut envelope, BTreeMap::new());

    assert_eq!(
        serde_json::to_value(envelope.item).unwrap()["output"],
        json!([
            healthy,
            caption,
            {"type":"input_text","text":"audio content omitted because its transcript is unavailable"},
        ])
    );
    assert_eq!(
        envelope.metadata.unwrap().file_audio_transcripts,
        BTreeMap::from([("file_healthy_clip".to_owned(), "Healthy recording.".into())])
    );
}

#[tokio::test]
async fn unreadable_tool_audio_over_budget_is_omitted_even_when_context_cost_is_capped() {
    use serde_json::json;

    let url = codex_utils_audio::audio_data_url("audio/wav", &[0; 48_000]);
    let caption = json!({"type":"input_text","text":"caption"});
    let parts = json!([caption, {"type":"input_audio","audio_url":url}]);
    assert_eq!(
        prepared_tool_output(parts, Default::default(), /*limit*/ 13_000).await,
        json!([caption, {"type":"input_text","text":"[omitted 1 audio items ...]"}])
    );
}

#[tokio::test]
async fn zero_cost_invalid_audio_cannot_expand_into_unbounded_error_text() {
    use codex_history::CodexHarnessMetadata;
    use serde_json::json;
    for producer_budgeted in [false, true] {
        let mut parts = vec![json!({"type":"input_text","text":"keep"})];
        parts.extend((0..100).map(|_| json!({"type":"input_audio","audio_url":""})));
        let metadata = CodexHarnessMetadata {
            producer_bounded_tool_audio: producer_budgeted,
            ..Default::default()
        };
        assert_eq!(
            prepared_tool_output(parts.into(), metadata, /*limit*/ 1).await,
            json!([{"type":"input_text","text":"keep"},{"type":"input_text","text":"[omitted 100 text items ...]"}])
        );
    }
}

#[tokio::test]
async fn known_producer_limit_keeps_the_replacement_and_following_caption() {
    use serde_json::json;
    let caption = json!({"type":"input_text","text":"caption"});
    let parts = json!([{"type":"input_audio","audio_url":""}, caption]);
    let metadata = codex_history::CodexHarnessMetadata {
        producer_bounded_tool_audio: true,
        history_truncation_token_limit: Some(100),
        ..Default::default()
    };
    let error = codex_utils_audio::decode_audio("").unwrap_err();
    assert_eq!(
        prepared_tool_output(parts, metadata, /*limit*/ 1).await,
        json!([{"type":"input_text","text":error.placeholder()},caption])
    );
}
