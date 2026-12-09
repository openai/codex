#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test_case::test_case(true; "user_message")]
#[test_case::test_case(false; "tool_output")]
fn audio_budget_evicts_the_matching_inline_transcript(user: bool) {
    let clip = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AA=="});
    let file = json!({"type":"input_audio","file_id":"file_old"});
    let label = json!({"type":"input_text","text":"Recordings"});
    let parts = json!([clip, file, label, clip, clip]);
    let item = if user {
        json!({"type":"message","role":"user","content":parts})
    } else {
        json!({"type":"function_call_output","call_id":"listen","output":parts})
    };
    let mut entry = ResponseItemEnvelope::new(serde_json::from_value(item).unwrap());
    let metadata = entry.metadata.get_or_insert_default();
    metadata
        .file_audio_transcripts
        .insert("file_old".into(), "old file".into());
    metadata.inline_audio_transcripts = vec![None, Some("evicted".into()), Some("retained".into())];
    let mut items = vec![entry];
    // Evict the middle recording and a file. Identical bytes cannot identify
    // the source, and the first missing transcript still takes up a slot.
    apply_edits(&mut items, BTreeMap::from([(0, vec![3, 1])]));
    let [entry] = items.as_slice() else {
        panic!("expected a retained item")
    };
    let body = serde_json::to_value(&entry.item).unwrap();
    assert_eq!(
        body[if user { "content" } else { "output" }],
        json!([clip, label, clip])
    );
    let metadata = entry.metadata.as_ref().unwrap();
    assert_eq!(
        metadata.inline_audio_transcripts,
        [None, Some("retained".into())]
    );
    assert!(metadata.file_audio_transcripts.is_empty());
}
