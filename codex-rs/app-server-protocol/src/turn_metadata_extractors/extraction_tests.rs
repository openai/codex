#![cfg(test)]

use super::extract;
use crate::ThreadItemPayload;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn search_keeps_the_visited_url_with_its_result_links() {
    let item = serde_json::from_value(json!({
        "type":"webSearch", "id":"s", "query":"unused",
        "action":{"type":"findInPage","url":"https://example.org"},
        "results":[{"type":"text_result","url":"https://example.org/result","title":"Page","snippet":"body"}]
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(extract(item, /*in_summary*/ false)).unwrap(),
        json!([
            {"type":"webSearch","query":null,"queries":[],"viewedUrl":"https://example.org",
             "links":[{"url":"https://example.org/result","title":"Page"}]}
        ])
    );
}

#[test]
fn search_groups_queries_and_links_without_repeating_the_record() {
    let item = serde_json::from_value(json!({
        "type":"webSearch", "id":"s", "query":"display",
        "action":{"type":"search","query":"original","queries":["a","b","a",""]},
        "results":[
            {"type":"text_result","url":"first"},
            {"type":"image_result","url":"image"},
            {"type":"text_result","title":"missing URL"},
            {"type":"other","url":"unknown"},
            {"url":"untyped"},
            {"type":"text_result","url":"second","title":"Page"}
        ]
    }))
    .unwrap();
    let source_bytes = serde_json::to_vec(&item).unwrap().len();
    let records = extract(item, /*in_summary*/ false).unwrap();
    assert!(serde_json::to_vec(&records).unwrap().len() <= source_bytes);
    assert_eq!(
        serde_json::to_value(records).unwrap(),
        json!([{
            "type":"webSearch","query":"original","queries":["a","b","a",""],"viewedUrl":null,
            "links":[{"url":"first","title":null},{"url":"second","title":"Page"}]
        }])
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
