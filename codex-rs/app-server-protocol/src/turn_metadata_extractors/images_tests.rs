#![cfg(test)]

use crate::turn_metadata_extractors::extract;
use pretty_assertions::assert_eq;
use serde_json::from_value;
use serde_json::json;
use serde_json::to_value;

#[test]
fn generated_image_preserves_prompt_presence_without_prompt_or_pixels() {
    for (prompt, panorama) in [
        (None, None),
        (Some("Blue square"), Some(false)),
        (Some("EQUIRECTANGULAR landscape"), Some(true)),
    ] {
        let image = from_value(json!({
            "type": "imageGeneration", "id": "image", "status": "completed",
            "result": "private pixels", "generationId": "gen", "revisedPrompt": prompt,
            "savedPathUri": "env://build/work/image.png"
        }))
        .unwrap();
        assert_eq!(
            to_value(extract(image, /*in_summary*/ false)).unwrap(),
            json!([{
                "type": "generatedImage", "status": "completed", "fileId": null,
                "generationId": "gen",
                "savedPath": null, "savedPathUri": "env://build/work/image.png",
                "hasPanoramaPrompt": panorama, "failure": null,
                "transparentBackground": null
            }])
        );
    }
}
