#![cfg(test)]

use crate::turn_metadata_extractors::extract;
use pretty_assertions::assert_eq;
use serde_json::from_value;
use serde_json::json;
use serde_json::to_value;

#[test]
fn supplied_images_keep_paths_and_original_preview_indexes() {
    let prompt = from_value(json!({
        "type": "userMessage", "id": "prompt",
        "content": [{"type": "localImage", "path": "photo.png"}]
    }))
    .unwrap();
    assert_eq!(
        to_value(extract(prompt, /*in_summary*/ true)).unwrap(),
        json!([{"type": "attachment", "path": "photo.png"}])
    );

    let steer = from_value(json!({
        "type": "userMessage", "id": "steer", "clientId": "voice-1",
        "content": [
            {"type": "text", "text": "Compare"},
            {"type": "image", "url": "DATA:image/png;base64,private"}
        ]
    }))
    .unwrap();
    assert_eq!(
        to_value(extract(steer, /*in_summary*/ false)).unwrap(),
        json!([
            {
                "type": "steer", "contentIndex": 0, "clientId": "voice-1",
                "input": {"type": "text", "text": "Compare", "text_elements": []}
            },
            {"type": "steerInlineImage", "contentIndex": 1}
        ])
    );
}
