//! Tests transcript capture at the history-recording boundary.
#![cfg(test)]

use std::collections::BTreeSet;

use codex_history::ResponseItemEnvelope;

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
