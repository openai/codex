//! Tests transcript capture at the history-recording boundary.
#![cfg(test)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use codex_history::ResponseItemEnvelope;
use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;
use crate::context::AudioTranscriptProvider;

#[test]
fn requires_every_non_rejected_user_audio_transcript() {
    let mut envelope = ResponseItemEnvelope::new(
        serde_json::from_value(serde_json::json!({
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

#[test]
fn transcript_evidence_budget_keeps_completed_recordings_and_siblings() {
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
    let long_transcript: Arc<str> = "b".repeat(5_000).into();
    let provider = AudioTranscriptProvider::new(move |file_id| match file_id {
        "file_speech" => Some(Arc::clone(&short_transcript)),
        "file_long" => Some(Arc::clone(&long_transcript)),
        "file_later" => Some("Speech after the transcript budget is full.".into()),
        "file_silence" => Some("".into()),
        _ => None,
    });

    capture_tool_audio(&provider, &mut envelope);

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
    assert_eq!(
        metadata.omitted_tool_audio_transcripts,
        BTreeSet::from(["file_later".to_owned()]),
    );
    let transcripts = metadata.file_audio_transcripts;
    assert_eq!(transcripts.len(), 3);
    assert_eq!(transcripts["file_speech"], transcript);
    assert!(transcripts["file_long"].contains('…'));
    assert!(transcripts["file_silence"].is_empty());
    assert_eq!(
        transcripts
            .values()
            .map(|text| approx_token_count(text))
            .sum::<usize>(),
        TOOL_TRANSCRIPT_TOKEN_LIMIT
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

    capture_tool_audio(&AudioTranscriptProvider::new(|_| None), &mut envelope);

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
    let output = json!([{"type":"input_audio","file_id":"file_speech"}]);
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
    );
    capture_tool_audio(&AudioTranscriptProvider::new(|_| None), &mut unavailable);

    assert_eq!(
        envelope.metadata.unwrap().file_audio_transcripts,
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
