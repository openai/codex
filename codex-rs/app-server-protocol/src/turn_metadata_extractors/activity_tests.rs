#![cfg(test)]

use crate::turn_metadata_extractors::extract;
use pretty_assertions::assert_eq;
use serde_json::from_value;
use serde_json::json;
use serde_json::to_value;

#[test]
fn commands_only_need_a_marker_unless_they_show_a_skill() {
    let command = |path| {
        let item = from_value(json!({
            "type": "commandExecution", "id": "command", "command": "private",
            "cwd": "/repo", "status": "completed", "aggregatedOutput": "private",
            "commandActions": [{
                "type": "read", "command": "private", "name": "file", "path": path
            }]
        }))
        .unwrap();
        extract(item, /*in_summary*/ false)
    };
    for path in ["/repo/skills/README.md", "/repo/docs/SKILL.md"] {
        assert_eq!(
            to_value(command(path)).unwrap(),
            json!([{"type": "command"}])
        );
    }
    assert_eq!(command("/plugins/helper/SKILL.md"), None);
    assert_eq!(command("/home/.codex/skills/test/SKILL.md"), None);
}

#[test]
fn commentary_is_distinct_from_reasoning_and_visible_messages() {
    let message = |text| {
        let item = from_value(json!({
            "type": "agentMessage", "id": "message", "text": text, "phase": "commentary"
        }))
        .unwrap();
        extract(item, /*in_summary*/ false)
    };
    assert_eq!(
        to_value(message("Checking Foo::new()")).unwrap(),
        json!([{"type":"commentary"}])
    );
    assert_eq!(message("::notice{title=Update}"), None);
    assert_eq!(message("I checked 【/repo/brief.pdf†L1】"), None);
    assert_eq!(message(":codex-file-citation{path=brief.pdf}"), None);
}

#[test]
fn viewed_image_requires_the_full_turn_even_when_the_owner_is_known() {
    let image = from_value(json!({
        "type": "imageView", "id": "view", "path": "/a.png", "pathUri": "env://build/a.png"
    }))
    .unwrap();
    assert_eq!(extract(image, /*in_summary*/ true), None);
}
