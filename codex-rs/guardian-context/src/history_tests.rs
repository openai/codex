#![cfg(test)]

use codex_protocol::models::ExecutedToolCall;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ReasoningItemContent;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;

use super::*;

fn message(text: &str) -> ResponseItem {
    serde_json::from_value(json!({
        "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]
    }))
    .unwrap()
}

fn tool(text: &str) -> ResponseItem {
    serde_json::from_value(json!({
        "type": "function_call_output", "call_id": "call", "output": text
    }))
    .unwrap()
}

#[test]
fn compaction_summary_is_excluded_without_dropping_user_messages() {
    let before = message("Earlier user message");
    let summary: ResponseItem = serde_json::from_value(json!({
        "type": "message", "role": "user",
        "content": [{"type": "input_text", "text": "Summary text"}],
        "internal_chat_message_metadata_passthrough": {
            "content_item_kinds": [COMPACTION_SUMMARY_KIND]
        }
    }))
    .unwrap();
    let after = message("Summary text");
    let mut history = TranscriptHistory::default();
    history.reset([before.clone().into(), summary.into(), after.clone().into()].iter());
    assert_eq!(history.items().collect::<Vec<_>>(), vec![&before, &after]);
}

#[test]
fn rollback_keeps_the_earlier_prefix_or_clears_an_evicted_boundary() {
    let items = [message("keep"), message("roll back"), tool("later")];
    let mut history = TranscriptHistory::default();
    history.reset(items.clone().map(Into::into).iter());
    let generation = history.generation();
    history.truncate_before(&items[1].clone().into());
    assert_eq!(history.items().collect::<Vec<_>>(), vec![&items[0]]);
    assert!(history.generation() > generation);
    history.truncate_before(&items[1].clone().into());
    assert_eq!(history.items().count(), 0);
}

#[test]
fn inherited_manual_approvals_stay_out_of_review_after_checkpoint_replay() {
    for content_type in ["input_text", "output_text"] {
        let approval: ResponseItem = serde_json::from_value(json!({
            "type": "message", "role": "developer", "content": [{
                "type": content_type, "text": format!("{}\nApproved action: original action", crate::MANUAL_APPROVAL_DEVELOPER_PREFIX)
            }]
        })).unwrap();
        let mut inherited = ResponseItemEnvelope::new(approval.clone());
        inherited
            .metadata
            .get_or_insert_default()
            .inherited_user_message = true;
        let mut history = TranscriptHistory::default();
        history.reset([inherited.clone(), approval.clone().into()].iter());
        assert_eq!(
            history.items().cloned().collect::<Vec<_>>(),
            vec![approval.clone()]
        );
        let checkpoint = history.checkpoint();
        assert_eq!(
            checkpoint.0[0], inherited,
            "model history keeps the original approval and provenance"
        );
        let mut restored = TranscriptHistory::default();
        restored.reset(checkpoint.0.iter());
        assert_eq!(
            restored.items().cloned().collect::<Vec<_>>(),
            vec![approval]
        );
    }
}

#[test]
fn each_kind_evicts_its_own_oldest_entries_without_reordering() {
    let users = [message("first"), message("second"), message("third")];
    let tools: Vec<_> = (0..MAX_ITEMS_PER_KIND)
        .map(|index| tool(&index.to_string()))
        .collect();
    let mut history = TranscriptHistory::default();
    history.record(&users[0].clone().into());
    history.record(&tool("old output").into());
    history.record(&users[1].clone().into());
    for item in &tools {
        history.record(&item.clone().into());
    }
    history.record(&users[2].clone().into());
    assert_eq!(
        history.items().collect::<Vec<_>>(),
        users[..2]
            .iter()
            .chain(&tools[63..])
            .chain(&users[2..])
            .collect::<Vec<_>>()
    );
    let generation = history.generation();
    let newer_users: Vec<_> = (0..MAX_ITEMS_PER_KIND)
        .map(|index| message(&index.to_string()))
        .collect();
    for item in &newer_users {
        history.record(&item.clone().into());
    }
    assert_eq!(
        history.items().collect::<Vec<_>>(),
        tools[63..].iter().chain(&newer_users).collect::<Vec<_>>()
    );
    assert!(history.generation() > generation);
}

#[test]
fn byte_limits_are_independent_and_oversized_items_do_not_clear_history() {
    let large = tool(&"x".repeat(MAX_BYTES_PER_KIND / 2));
    let keep = message("keep this");
    let mut history = TranscriptHistory::default();
    history.record(&large.clone().into());
    history.record(&keep.clone().into());
    history.record(&large.clone().into());
    assert_eq!(history.items().collect::<Vec<_>>(), vec![&keep, &large]);

    let oversized = "x".repeat(MAX_BYTES_PER_KIND);
    history.record(&message(&oversized).into());
    history.record(&tool(&oversized).into());
    let mut reasoning = ResponseItemEnvelope::new(ResponseItem::Reasoning {
        id: None,
        summary: Vec::new(),
        // Serialization omits this content, but retention must still count it.
        content: Some(vec![ReasoningItemContent::Text { text: oversized }]),
        encrypted_content: Some("opaque".to_owned()),
        internal_chat_message_metadata_passthrough: None,
    });
    history.record(&reasoning);
    reasoning.item.clear_encrypted_content();
    history.record(&reasoning);
    assert_eq!(history.items().collect::<Vec<_>>(), vec![&keep, &large]);
}

#[test]
fn reasoning_projection_preserves_checkpoint_provenance_and_review_inputs() {
    let legacy: GuardianHistoryCheckpoint = serde_json::from_value(json!([
        message("Check the build."),
        {
            "type": "reasoning", "id": "rs_item042",
            "id_allocation": {"prefix": "rs", "salt": "item", "ordinal": 9, "value": 42},
            "summary": [{"type": "summary_text", "text": "Check the logs."}],
            "content": [
                {"type": "reasoning_text", "text": "Read the build log."},
                {"type": "text", "text": "Look for failures."}
            ],
            "encrypted_content": "parent ciphertext",
            "internal_chat_message_metadata_passthrough": {"turn_id": "turn-1"},
            "guardian_metadata": {"history_sequence": 7}
        },
        {"type": "reasoning", "id": "rs_empty", "summary": [], "encrypted_content": "parent ciphertext"},
        {
            "type": "function_call", "name": "check", "arguments": "{}",
            "call_id": "call", "encrypted_content": "tool ciphertext"
        }
    ])).unwrap();
    let mut history = TranscriptHistory::default();
    history.reset(&legacy.0);
    let mut expected = legacy.clone();
    for entry in &mut expected.0 {
        if let ResponseItem::Reasoning {
            encrypted_content, ..
        } = &mut entry.item
        {
            *encrypted_content = None;
        }
    }
    let projected = history.checkpoint();
    assert_eq!(projected, expected);
    let wire = serde_json::to_value(projected).unwrap();
    // ResponseItemId equality only compares wire IDs.
    assert_eq!(wire[1]["id_allocation"]["ordinal"], 9);
    let checkpoint: GuardianHistoryCheckpoint = serde_json::from_value(wire).unwrap();
    assert_eq!(checkpoint, expected);
    let mut restored = TranscriptHistory::default();
    restored.reset(&checkpoint.0);

    let original = legacy
        .0
        .into_iter()
        .map(|entry| entry.item)
        .collect::<Vec<_>>();
    for mut profile in [
        crate::ContextProfile::synchronous(),
        crate::ContextProfile::asynchronous(),
    ] {
        for include_reasoning in [false, true] {
            profile.transcript.options.include_reasoning = include_reasoning;
            let prepare = |source: &dyn SectionHistory| {
                let entries = crate::collect_transcript(source, &profile.transcript);
                profile
                    .prepare_transcript(&entries, /*entry_number_offset*/ 0)
                    .items
            };
            let before = prepare(&original);
            assert_eq!(prepare(&history), before);
            assert_eq!(prepare(&restored), before);
        }
    }
}

#[test]
fn reasoning_uses_projected_bytes_before_and_after_resume() {
    let user = ResponseItemEnvelope::new(message("Keep this instruction."));
    let older = ResponseItemEnvelope::new(tool(&"x".repeat(MAX_BYTES_PER_KIND - 8192)));
    let reasoning = ResponseItemEnvelope::new(ResponseItem::Reasoning {
        id: None,
        summary: Vec::new(),
        content: Some(vec![ReasoningItemContent::ReasoningText {
            text: "Check the result.".into(),
        }]),
        encrypted_content: Some("x".repeat(MAX_BYTES_PER_KIND)),
        internal_chat_message_metadata_passthrough: None,
    });
    let next = ResponseItemEnvelope::new(tool(&"y".repeat(8192)));
    for budgeting in [ContextBudgeting::Fixed, ContextBudgeting::Elastic] {
        let mut live = TranscriptHistory::new(/*generation*/ 0, budgeting);
        live.record(&user);
        live.record(&older);
        live.record(&reasoning);
        assert_eq!(live.items.len(), 3);
        let encoded = serde_json::to_vec(&live.checkpoint()).unwrap();
        let checkpoint: GuardianHistoryCheckpoint = serde_json::from_slice(&encoded).unwrap();
        let mut resumed = TranscriptHistory::new(/*generation*/ 0, budgeting);
        resumed.reset(&checkpoint.0);
        assert_eq!(live.items, resumed.items);
        live.record(&next);
        resumed.record(&next);
        assert_eq!(live.items, resumed.items);
        assert_eq!(
            live.reviewable_items().collect::<Vec<_>>(),
            vec![&user, &checkpoint.0[2], &next]
        );
    }
}

#[test]
fn oversized_inline_audio_keeps_its_evidence_across_review_checkpoints() {
    let url = "x".repeat(MAX_BYTES_PER_KIND);
    let clip = json!({"type":"input_audio", "audio_url":url});
    let frame = json!({"type":"input_image", "image_url":url});
    let source = AudioReference::Inline { audio_url: url };
    let slot = AudioReference::Inline {
        audio_url: String::new(),
    };
    let mut history = TranscriptHistory::default();
    for item in [
        json!({"type":"message", "role":"user", "content":[clip]}),
        json!({"type":"function_call_output", "call_id":"listen", "output":[frame, clip]}),
    ] {
        let mut original = ResponseItemEnvelope::new(serde_json::from_value(item).unwrap());
        original
            .metadata
            .get_or_insert_default()
            .inline_audio_transcripts = vec![Some("A recording".into())];
        history.record(&original);
        assert_eq!(original.item.audio_references().next(), Some(&source));
    }

    let encoded = serde_json::to_vec(&history.checkpoint()).unwrap();
    assert!(encoded.len() < 1024);
    let checkpoint: GuardianHistoryCheckpoint = serde_json::from_slice(&encoded).unwrap();
    let mut restored = TranscriptHistory::default();
    restored.reset(&checkpoint.0);
    assert_eq!(restored.reviewable_items().count(), 2);
    for entry in restored.reviewable_items() {
        assert_eq!(entry.item.audio_references().next(), Some(&slot));
        assert_eq!(
            entry.metadata.as_ref().unwrap().inline_audio_transcripts,
            vec![Some("A recording".into())]
        );
    }
}

#[test]
fn review_projection_keeps_small_frames_and_captions_in_place() {
    let frame = json!({"type":"input_image", "image_url":"data:image/png;base64,AA=="});
    let caption = json!({"type":"input_text", "text":"Before the recording"});
    let clip = json!({"type":"input_audio", "audio_url":"data:audio/wav;base64,AA=="});
    let slot = json!({"type":"input_audio", "audio_url":""});
    let file = json!({"type":"input_audio", "file_id":"file_speech"});
    let mut history = TranscriptHistory::default();
    let mut expected = Vec::new();
    for (mut value, field) in [
        (json!({"type":"message", "role":"user"}), "content"),
        (
            json!({"type":"function_call_output", "call_id":"listen", "name":"recording"}),
            "output",
        ),
        (
            json!({"type":"custom_tool_call_output", "call_id":"watch"}),
            "output",
        ),
    ] {
        value[field] = json!([frame, caption, clip, file, clip]);
        let mut envelope =
            ResponseItemEnvelope::new(serde_json::from_value(value.clone()).unwrap());
        envelope
            .metadata
            .get_or_insert_default()
            .inline_audio_transcripts = vec![Some("First".into()), Some("Second".into())];
        history.record(&envelope);
        value[field] = json!([frame, caption, slot, file, slot]);
        expected.push(ResponseItemEnvelope {
            item: serde_json::from_value(value).unwrap(),
            metadata: envelope.metadata,
        });
    }
    assert_eq!(
        history.reviewable_items().collect::<Vec<_>>(),
        expected.iter().collect::<Vec<_>>()
    );
}

#[test]
fn tool_metadata_is_retained_without_changing_retention_size() {
    let before = tool("keep this");
    let mut plain = tool(&"x".repeat(MAX_BYTES_PER_KIND - 4096));
    plain.set_turn_id_if_missing("turn-1");
    let mut recorded = plain.clone();
    recorded.append_executed_tool_calls(vec![ExecutedToolCall::new(
        "command".to_string(),
        json!({"command": "x".repeat(7000)}),
    )]);
    recorded.mark_tool_calls_complete();
    let mut baseline = TranscriptHistory::default();
    let mut with_metadata = TranscriptHistory::default();
    baseline.reset([before.clone().into(), plain.clone().into()].iter());
    with_metadata.reset([before.clone().into(), recorded.clone().into()].iter());
    assert_eq!(
        with_metadata.items().collect::<Vec<_>>(),
        vec![&before, &recorded]
    );
    assert_eq!(
        with_metadata
            .items
            .iter()
            .map(|(_, size)| *size)
            .collect::<Vec<_>>(),
        baseline
            .items
            .iter()
            .map(|(_, size)| *size)
            .collect::<Vec<_>>()
    );
    assert_eq!(with_metadata.generation(), baseline.generation());
}

#[test]
fn oversized_user_images_preserve_text_and_metadata_in_order() {
    let before = tool("earlier tool result");
    let after = message("later message");
    let text_only: ResponseItem = serde_json::from_value(json!({
        "type": "message", "id": "user-1", "role": "user", "phase": "commentary",
        "internal_chat_message_metadata_passthrough": {"turn_id": "turn-1"},
        "content": [
            {"type": "input_text", "text": "Do not publish anything."},
            {"type": "output_text", "text": "Only inspect the attached image."}
        ]
    }))
    .unwrap();
    for image_bytes in [16, MAX_BYTES_PER_KIND] {
        let mut with_image = text_only.clone();
        let ResponseItem::Message { content, .. } = &mut with_image else {
            unreachable!()
        };
        content.insert(
            /*index*/ 1,
            ContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from(format!(
                        "data:image/png;base64,{}",
                        "A".repeat(image_bytes)
                    )),
                },
                detail: Some(codex_protocol::models::ImageDetail::Original),
            },
        );
        let mut history = TranscriptHistory::default();
        history.record(&before.clone().into());
        history.record(&with_image.clone().into());
        history.record(&after.clone().into());
        let expected = if image_bytes < MAX_BYTES_PER_KIND {
            &with_image
        } else {
            &text_only
        };
        assert_eq!(
            history.items().collect::<Vec<_>>(),
            vec![&before, expected, &after]
        );
    }
}

#[test]
fn rollback_discards_assistant_sources_without_ordering_in_old_backups() {
    let original = ResponseItemEnvelope::new(message("Staging only."));
    let assistant = ResponseItemEnvelope::new(serde_json::from_value(json!({
        "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Deploy?"}]
    })).unwrap());
    let boundary = ResponseItemEnvelope {
        item: message("Queued input"),
        metadata: Some(codex_history::CodexHarnessMetadata {
            user_input_order: Some(1),
            ..Default::default()
        }),
    };
    let mut history = TranscriptHistory::default();
    history.reset([&original, &assistant, &boundary]);
    history.truncate_before(&boundary);
    assert_eq!(history.items().collect::<Vec<_>>(), vec![&original.item]);
}

#[test]
fn elastic_storage_keeps_full_entries_past_the_fixed_count_bound_and_on_replay() {
    const ENTRY_COUNT: usize = MAX_ITEMS_PER_KIND + 1;
    let entries: Vec<ResponseItemEnvelope> = (0..ENTRY_COUNT)
        .flat_map(|index| {
            let text = index.to_string();
            [message(&text).into(), tool(&text).into()]
        })
        .collect();
    let mut history = TranscriptHistory::new(/*generation*/ 0, ContextBudgeting::Elastic);
    history.reset(entries.iter());
    let expected = GuardianHistoryCheckpoint(entries);
    assert_eq!(history.checkpoint(), expected);

    let mut restored = TranscriptHistory::new(history.generation(), ContextBudgeting::Elastic);
    restored.reset(expected.0.iter());
    assert_eq!(restored.checkpoint(), expected);
}

#[test]
fn elastic_byte_overflow_evicts_whole_non_user_entries_to_the_low_watermark() {
    const SMALL_TOOL_BYTES: usize = MAX_BYTES_PER_KIND / 4;
    const LARGE_TOOL_BYTES: usize = SMALL_TOOL_BYTES + SMALL_TOOL_BYTES / 2;
    const EXISTING_TOOL_COUNT: usize = 3;
    let user = message("Keep the original user instruction complete.");
    let older = tool(&"x".repeat(SMALL_TOOL_BYTES));
    let newest = tool(&"y".repeat(LARGE_TOOL_BYTES));
    let mut history = TranscriptHistory::new(/*generation*/ 0, ContextBudgeting::Elastic);
    history.record(&user.clone().into());
    for _ in 0..EXISTING_TOOL_COUNT {
        history.record(&older.clone().into());
    }
    let generation = history.generation();
    history.record(&newest.clone().into());
    assert_eq!(history.items().collect::<Vec<_>>(), vec![&user, &newest]);
    assert!(history.generation() > generation);
}
