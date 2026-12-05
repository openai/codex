//! Captures host-provided user and tool audio transcripts in durable history metadata.
//! User audio must resolve before admission. Tool audio is paired with its
//! transcript after media preparation has resolved the final file reference.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Context;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::AudioReference;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_string::approx_bytes_for_tokens;
use codex_utils_string::approx_token_count;
use codex_utils_string::truncate_middle_with_marker;

use crate::context::AudioTranscriptProvider;

/// Bounds the transcript evidence stored with each tool result.
const TOOL_TRANSCRIPT_TOKEN_LIMIT: usize = 1_000;
const OMITTED_AUDIO: &str = "audio content omitted because its transcript is unavailable";

pub(super) fn capture_user_audio(
    provider: &AudioTranscriptProvider,
    envelope: &mut ResponseItemEnvelope,
    rejected_file_ids: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let transcripts = envelope
        .item
        .file_audio_ids()
        .filter(|file_id| {
            !rejected_file_ids.contains(*file_id)
                && !envelope
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.file_audio_transcripts.contains_key(*file_id))
        })
        .map(|file_id| {
            let text = provider
                .get_transcript_for_file_id(file_id)
                .context("audio transcript provider returned an incomplete batch")?;
            Ok((file_id.clone(), text))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if !transcripts.is_empty() {
        envelope
            .metadata
            .get_or_insert_default()
            .file_audio_transcripts
            .extend(transcripts);
    }
    Ok(())
}

pub(super) fn capture_tool_audio(
    provider: &AudioTranscriptProvider,
    envelope: &mut ResponseItemEnvelope,
) {
    let ResponseItemEnvelope { item, metadata } = envelope;
    let (output, require_transcript) = match item {
        ResponseItem::FunctionCallOutput {
            call_id: Some(_),
            output,
            ..
        }
        | ResponseItem::CustomToolCallOutput { output, .. } => (output, true),
        ResponseItem::FunctionCallOutput {
            call_id: None,
            name: Some(_),
            output,
            ..
        } => (output, false),
        _ => return,
    };
    if !output.contains_audio() {
        return;
    }
    let Some(parts) = output.content_items_mut() else {
        return;
    };
    let metadata = metadata.get_or_insert_default();
    let transcripts = &mut metadata.file_audio_transcripts;
    let omitted = &mut metadata.omitted_tool_audio_transcripts;
    let preloaded = std::mem::take(transcripts);
    let preloaded_omissions = std::mem::take(omitted);
    let mut remaining = TOOL_TRANSCRIPT_TOKEN_LIMIT;
    let original_part_count = parts.len();
    parts.retain(|part| {
        let FunctionCallOutputContentItem::InputAudio { audio } = part else {
            return true;
        };
        let AudioReference::File { file_id } = audio else {
            return !require_transcript;
        };
        if transcripts.contains_key(file_id) || omitted.contains(file_id) {
            return true;
        }
        if preloaded_omissions.contains(file_id) {
            omitted.insert(file_id.clone());
            return true;
        }
        let Some(text) = preloaded
            .get(file_id)
            .cloned()
            .or_else(|| provider.get_transcript_for_file_id(file_id))
        else {
            // A caller-supplied standalone result has optional transcript preloading.
            return !require_transcript;
        };
        let text = if text.trim().is_empty() {
            Arc::from("")
        } else if approx_token_count(&text) > remaining {
            const MARKER: &str = "…";
            let excerpt =
                truncate_middle_with_marker(&text, approx_bytes_for_tokens(remaining), MARKER);
            if matches!(excerpt.trim(), "" | MARKER) {
                omitted.insert(file_id.clone());
                return true;
            }
            Arc::from(excerpt)
        } else {
            text
        };
        remaining -= approx_token_count(&text);
        transcripts.insert(file_id.clone(), text);
        true
    });
    if parts.len() == original_part_count {
        return;
    }
    // As with output truncation notices, append one bounded diagnostic after
    // admission, so it cannot displace an already admitted sibling.
    if parts.is_empty() {
        output.body = FunctionCallOutputBody::Text(OMITTED_AUDIO.into());
    } else {
        parts.push(FunctionCallOutputContentItem::InputText {
            text: OMITTED_AUDIO.into(),
        });
    }
}

#[cfg(test)]
#[path = "audio_transcript_capture_tests.rs"]
mod tests;
