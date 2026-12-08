#![cfg(test)]
use super::*;
use chrono::TimeZone;
use ratatui::text::Text;
use serde_json::json;

#[test]
fn primary_dot_transcript_reflows() {
    let render = |width, author: &str, receipt: Option<&str>| {
        let message = serde_json::from_value(json!({
            "id": "one", "role": "user", "account_user_id": author,
            "created_at": Local.with_ymd_and_hms(2026, 10, 23, 8, 15, 0).unwrap(),
            "reactions": if author == "viewer" { json!({"dot-member":"👍"}) } else { serde_json::Value::Null },
            "content": { "text": "Let me check the latest build and report what changed." }
        }))
        .unwrap();
        let cell = DotMessageCell {
            quote: Some(QuoteStyle::Link),
            reply_label: None,
            reaction_status: None,
            links: Vec::new(),
            message: std::sync::Arc::new(message),
            show_time: false,
            viewer: "viewer".into(),
            receipt: receipt.map(str::to_owned),
        };
        Text::from(cell.display_lines(width))
    };
    let mut frames = vec![
        render(75, "dot-member", None),
        render(31, "dot-member", None),
    ];
    let header = crate::dot::cell::Header::new("My Dot", Some(crate::dot::live::Activity::Working));
    frames.push(Text::from(header.display_lines(/*width*/ 75)));
    for receipt in ["Sending…", "Delivered", "Read 08:15"] {
        frames.push(render(75, "viewer", Some(receipt)));
    }
    insta::assert_snapshot!(
        frames
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n---\n")
    );
}
#[test]
fn reply_cell_shows_parent_and_reply_count() {
    let cell = DotMessageCell {
        quote: Some(QuoteStyle::Link),
        reaction_status: None,
        reply_label: Some(ReplyLabel::Count(2)),
        links: Vec::new(),
        message: std::sync::Arc::new(serde_json::from_value(json!({
            "id": "response", "role": "user", "account_user_id": "dot-member",
            "created_at": "2026-10-24T00:00:00Z", "content": {"text":"Friday works."},
            "reply_to": {"message_id":"parent", "message":{"account_user_id":"viewer","content":{"text":"Meet **Friday**?"}}}
        })).unwrap()),
        show_time: false,
        viewer: "viewer".into(),
        receipt: None,
    };
    let text = Text::from(cell.display_lines(/*width*/ 43)).to_string();
    insta::assert_snapshot!(text, @r"
    dot │ ↪ In reply to you · Meet Friday?
        │ Friday works.
        │ 2 replies ›
    ");
}

#[test]
fn dot_task_label_preserves_source_text_and_shows_status() {
    let id = codex_protocol::ThreadId::new();
    let body = "Take a look at the release notes before the team meeting.";
    let message = serde_json::from_value(json!({
        "id": "one",
        "role": "user",
        "account_user_id": "dot-member",
        "created_at": "2026-10-23T08:15:00Z",
        "content": {"text": body,
            "attachments": [{"type": "thread", "thread_id": id.to_string()}]}
    }))
    .unwrap();
    let cell = DotMessageCell {
        quote: Some(QuoteStyle::Link),
        reply_label: None,
        reaction_status: None,
        message: Arc::new(message),
        viewer: "viewer".into(),
        show_time: false,
        receipt: None,
        links: vec![crate::dot::session::Link {
            id,
            title: "Release notes".into(),
            state: "Idle",
        }],
    };
    let rows = cell.display_hyperlink_lines(/*width*/ 40);
    let (chip, body_rows) = rows.split_last().unwrap();
    assert!(body_rows.len() > 1);
    assert!(body_rows.iter().all(|row| {
        row.source
            .as_ref()
            .is_some_and(|source| source.text.as_ref() == body)
    }));
    assert!(chip.hyperlinks.is_empty());
    insta::assert_snapshot!(chip.line.to_string().trim(), @"│ ›_ Release notes  Idle");
}
