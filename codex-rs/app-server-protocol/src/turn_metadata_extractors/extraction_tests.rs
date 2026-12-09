#![cfg(test)]

use super::extract;
use crate::ThreadItemPayload;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn search_keeps_visited_url_and_result_link_in_separate_facts() {
    let item = serde_json::from_value(json!({
        "type":"webSearch", "id":"s", "query":"unused",
        "action":{"type":"findInPage","url":"https://example.org"},
        "results":[{"url":"https://example.org/result","title":"Page","snippet":"body"}]
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(extract(item, /*in_summary*/ false)).unwrap(),
        json!([
            {"type":"webSearch","query":null,"queries":[],"viewedUrl":"https://example.org","links":[]},
            {"type":"webSearch","query":null,"queries":[],"viewedUrl":null,"links":[{"url":"https://example.org/result","title":"Page"}]}
        ])
    );
}

#[test]
fn search_keeps_the_single_query_when_there_is_no_list() {
    let item = serde_json::from_value(json!({
        "type":"webSearch", "id":"s", "query":"display",
        "action":{"type":"search","query":"original"}
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(extract(item, /*in_summary*/ false)).unwrap(),
        json!([{"type":"webSearch","query":"original","queries":[],"viewedUrl":null,"links":[]}])
    );
}

#[test]
fn reasoning_checks_every_summary_section_and_ignores_raw_content() {
    let reasoning = |summary| {
        let item = ThreadItemPayload::Reasoning {
            id: "r".into(),
            summary,
            content: vec!["private".into()],
        };
        extract(item, /*in_summary*/ false)
    };
    assert_eq!(reasoning(vec![String::new()]), Some(vec![]));
    assert_eq!(
        serde_json::to_value(reasoning(vec![String::new(), "later".into()])).unwrap(),
        json!([{"type": "reasoning"}])
    );
}
