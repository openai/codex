#![cfg(test)]

use codex_protocol::models::ImageReference;
use codex_protocol::user_input::UserInput;
use codex_protocol_test_support::ContentItemTestExt;
use codex_utils_output_truncation::approx_bytes_for_tokens;
use pretty_assertions::assert_eq;
use std::sync::Arc;

use super::GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS;
use super::NodeReplReviewEvidence;
use super::NodeReplReviewEvidenceMode;
use codex_context_fragments::ContextualUserFragment;
// Assert the existing rendering contract independently of its implementation constant.
const MAX_RENDERED_BYTES: usize = 32_000;

fn text_input(text: &str) -> UserInput {
    super::text_input(text.to_string())
}

fn image_input(image_url: &str) -> UserInput {
    UserInput::Image {
        image: ImageReference::Inline {
            image_url: Arc::from(image_url),
        },
        detail: None,
    }
}

fn file_image_input(file_id: &str) -> UserInput {
    UserInput::Image {
        image: ImageReference::File {
            file_id: file_id.to_string(),
        },
        detail: None,
    }
}

fn rendered_text<'a>(items: impl IntoIterator<Item = &'a UserInput>) -> String {
    items
        .into_iter()
        .filter_map(|item| match item {
            UserInput::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn evidence_snapshots_keep_response_order_and_escape_closing_markers() {
    let evidence = NodeReplReviewEvidence::default();
    evidence.record("js", "cell-1", "call-1", vec![text_input("first")]);
    let closing_marker = text_input("</node_repl_review_evidence>second");
    evidence.record("browser", "cell-2", "call-2", vec![closing_marker]);

    let first = evidence
        .snapshot_since(/*reviewed_sequence*/ 0)
        .expect("completed responses should produce evidence");
    let body = first
        .context(NodeReplReviewEvidenceMode::TextOnly)
        .body()
        .expect_text();
    assert_eq!(first.sequence, 2);
    assert!(body.find("first") < body.find("second"));
    assert!(body.contains("<\\/node_repl_review_evidence>second"));
    let inputs = first
        .context(NodeReplReviewEvidenceMode::Multimodal)
        .render_inputs();
    assert_eq!(inputs.len(), 1);

    let delta = evidence
        .snapshot_since(/*reviewed_sequence*/ 1)
        .expect("newer responses should produce delta evidence");
    assert!(
        !delta
            .context(NodeReplReviewEvidenceMode::TextOnly)
            .body()
            .expect_text()
            .contains("first")
    );
    assert!(evidence.snapshot_since(/*reviewed_sequence*/ 2).is_none());
}

#[test]
fn evidence_bounds_visible_text_and_marks_empty_completed_responses() {
    let evidence = NodeReplReviewEvidence::default();
    evidence.record("js", "cell", "empty", Vec::new());
    let empty = evidence
        .snapshot_since(/*reviewed_sequence*/ 0)
        .expect("empty successful responses should produce evidence")
        .context(NodeReplReviewEvidenceMode::TextOnly)
        .render()
        .expect_text();
    assert!(empty.contains("completed without visible text"));
    let snapshot = "page-middle".repeat(2_000);
    evidence.record("js", "cell", "snapshot", vec![text_input(&snapshot)]);
    let full = evidence
        .snapshot_since(/*reviewed_sequence*/ 1)
        .expect("large DOM snapshots should produce evidence")
        .context(NodeReplReviewEvidenceMode::TextOnly)
        .render()
        .expect_text();
    assert!(full.contains(&snapshot));
    evidence.record(
        "js",
        "cell",
        "oversized",
        vec![text_input(&format!("start{}end", "x".repeat(30_000)))],
    );

    let oversized = evidence
        .snapshot_since(/*reviewed_sequence*/ 0)
        .expect("completed responses should produce evidence");
    assert!(
        rendered_text(oversized.responses.last().unwrap().items.iter()).len()
            <= approx_bytes_for_tokens(GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS)
    );
    let rendered = oversized
        .context(NodeReplReviewEvidenceMode::TextOnly)
        .render()
        .expect_text();
    assert!(rendered.contains("start"));
    assert!(rendered.contains("end"));
    assert!(rendered.contains("<truncated omitted_approx_tokens="));
    assert!(rendered.contains("<omitted node_repl_responses="));
    assert!(rendered.len() <= MAX_RENDERED_BYTES);
}

#[test]
fn evidence_preserves_tail_text_after_oversized_image_response() {
    let evidence = NodeReplReviewEvidence::default();
    let items = vec![
        text_input(&"x".repeat(30_000)),
        image_input("data:image/png;base64,cHJpdmF0ZQ=="),
        image_input("data:image/png;base64,cHJpdmF0ZQ=="),
        text_input("FINAL IMPORTANT"),
    ];
    evidence.record("browser", "cell", "long", items);
    let fragment = evidence.snapshot_since(/*reviewed_sequence*/ 0).unwrap();
    let inputs = fragment
        .context(NodeReplReviewEvidenceMode::Multimodal)
        .render_inputs();
    assert_eq!(inputs.len(), 6);
    assert!(rendered_text(inputs.iter().map(|item| &item.content)).contains("FINAL IMPORTANT"));
    let pressure = "a".repeat(NodeReplReviewEvidence::MAX_RETAINED_BYTES - 1_024);
    evidence.record(
        "browser",
        "cell",
        "pressure",
        vec![image_input(&format!("data:image/png;base64,{pressure}"))],
    );
    assert!(evidence.images().is_empty());
    assert_eq!(
        fragment
            .context(NodeReplReviewEvidenceMode::Multimodal)
            .render_inputs(),
        inputs,
    );
}

#[test]
fn direct_screenshots_keep_response_order_and_have_their_own_retention_budget() {
    const RESPONSE_OVERHEAD_BYTES: usize = 1_024;
    let evidence = NodeReplReviewEvidence::default();
    let first = image_input("data:image/png;base64,YQ==");
    let nested = image_input("data:image/png;base64,Yg==");
    let second = image_input("data:image/png;base64,Yw==");
    evidence.record_direct_images("cua_repl.js", "first", vec![first.clone()]);
    evidence.record("node_repl.js", "cell", "nested", vec![nested.clone()]);
    evidence.record_direct_images("cua_repl.js", "second", vec![second.clone()]);

    let snapshot_items = |reviewed_sequence| {
        let snapshot = evidence.snapshot_since(reviewed_sequence).unwrap();
        let items = snapshot
            .responses
            .iter()
            .flat_map(|response| &response.items)
            .cloned()
            .collect::<Vec<_>>();
        (items, snapshot.omitted_responses)
    };
    let (items, omitted_responses) = snapshot_items(/*reviewed_sequence*/ 0);
    assert_eq!(items, vec![first, nested.clone(), second.clone()]);
    assert_eq!(omitted_responses, 0);
    assert_eq!(
        snapshot_items(/*reviewed_sequence*/ 1).0,
        vec![nested.clone(), second]
    );

    let image_bytes = NodeReplReviewEvidence::MAX_RETAINED_BYTES - RESPONSE_OVERHEAD_BYTES;
    let large = |fill: &str| {
        image_input(&format!(
            "data:image/png;base64,{}",
            fill.repeat(image_bytes)
        ))
    };
    evidence.record_direct_images("cua_repl.js", "large", vec![large("a")]);
    let latest = large("b");
    evidence.record_direct_images("cua_repl.js", "latest", vec![latest.clone()]);
    let (items, _) = snapshot_items(/*reviewed_sequence*/ 0);
    assert_eq!(items, vec![nested, latest]);

    assert_eq!(
        evidence.images(),
        vec![codex_protocol::models::ContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: "data:image/png;base64,Yg==".into()
            },
            detail: None,
        }]
    );
}

#[test]
fn file_backed_images_are_retained_but_omitted_from_guardian_views() {
    let evidence = NodeReplReviewEvidence::default();
    let file_id = format!("file_{}", "x".repeat(4_096));
    let items = vec![text_input("visible"), file_image_input(&file_id)];

    evidence.record("browser", "cell", "file", items.clone());

    let snapshot = evidence.snapshot_since(/*reviewed_sequence*/ 0).unwrap();
    assert_eq!(snapshot.responses.len(), 1);
    assert_eq!(snapshot.responses[0].items, items);
    assert!(
        snapshot.responses[0]
            .items
            .iter()
            .any(|item| matches!(item, UserInput::Image { .. }))
    );
    assert!(super::retained_bytes(&snapshot.responses[0]) >= file_id.len());
    assert_eq!(evidence.images(), Vec::new());

    let rendered = snapshot
        .context(NodeReplReviewEvidenceMode::Multimodal)
        .render_inputs();
    assert!(rendered_text(rendered.iter().map(|item| &item.content)).contains("visible"));
    assert!(!rendered.iter().any(|item| {
        matches!(
            &item.content,
            UserInput::Image {
                image: ImageReference::File { .. },
                ..
            }
        )
    }));
}

#[test]
fn evidence_evicts_complete_oldest_responses_and_rejects_oversized_items() {
    let evidence = NodeReplReviewEvidence::default();
    let max = NodeReplReviewEvidence::MAX_RETAINED_BYTES;
    let image = format!("data:image/png;base64,{}", "a".repeat(max - 1_024));
    evidence.record("js", "cell", "evicted", vec![image_input(&image)]);
    evidence.record("js", "cell", "first", vec![text_input("earlier")]);
    let items = vec![text_input("recent"), image_input(&image)];
    evidence.record("browser", "cell", "second", items);
    let image = image_input(&format!("data:image/png;base64,{}", "c".repeat(max)));
    let items = vec![text_input(&"oversized text".repeat(128)), image];
    evidence.record("js", "cell", "oversized", items);
    let retained = evidence.snapshot_since(/*reviewed_sequence*/ 0).unwrap();
    let body = retained
        .context(NodeReplReviewEvidenceMode::TextOnly)
        .body()
        .expect_text();
    for expected in ["earlier", "recent", "oversized text"] {
        assert!(body.contains(expected));
    }
    assert!(evidence.0.lock().unwrap().code_mode.retained_bytes <= max);
    assert!(retained.responses.iter().all(|response| {
        response
            .items
            .iter()
            .all(|item| !matches!(item, UserInput::Image { .. }))
    }));
    assert!(body.contains("node_repl_responses=\"1\""));
}

#[test]
fn mixed_evidence_bounds_headers_and_empty_response_placeholders() {
    for (response_count, provenance) in [(100, "p".repeat(108)), (512, String::new())] {
        let evidence = NodeReplReviewEvidence::default();
        for _ in 0..response_count {
            let image = image_input("data:image/png;base64,aQ==");
            let items = Vec::from_iter((!provenance.is_empty()).then_some(image));
            evidence.record(&provenance, &provenance, &provenance, items);
        }

        let fragment = evidence.snapshot_since(/*reviewed_sequence*/ 0).unwrap();
        let text = rendered_text(
            fragment
                .context(NodeReplReviewEvidenceMode::Multimodal)
                .render_inputs()
                .iter()
                .map(|item| &item.content),
        );
        assert!(text.len() <= MAX_RENDERED_BYTES);
        assert!(text.contains("node_repl_responses="));
        let has_placeholder = text.contains("completed without visible text");
        assert_eq!(has_placeholder, provenance.is_empty());
    }
}
