#![cfg(test)]
use super::messages_with_receipt;
use crate::dot::transport::Message;
use crate::dot::transport::Receipt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;

#[test]
fn receipt_tracks_the_latest_outgoing_message() {
    let message = |id: &str, request: &str, second: u8| -> Arc<Message> {
        serde_json::from_value(json!({
            "id": id, "request_id": request, "created_at": format!("2026-10-24T00:00:{second:02}Z"),
            "role": "user", "account_user_id": "viewer", "content": {"text": "OK"}
        }))
        .unwrap()
    };
    let local_a = message("local:a", "a", 1);
    let local_b = message("local:b", "b", 2);
    let first = message("server-a", "a", 1);
    let second = message("server-b", "b", 2);
    let mut read = Receipt {
        account_user_id: "dot".into(),
        last_read_at: first.created_at,
        read_cursor_updated_at: None,
    };
    for (history, pending, expected) in [
        (
            vec![],
            vec![local_a.clone().into(), local_b.into()],
            [("local:a", None), ("local:b", Some("Sending…"))],
        ),
        (
            vec![second.clone()],
            vec![local_a.into()],
            [("local:a", None), ("server-b", Some("Delivered"))],
        ),
        (
            vec![first, second.clone()],
            Vec::new(),
            [("server-a", None), ("server-b", Some("Delivered"))],
        ),
    ] {
        let rows = messages_with_receipt(&history, &pending, "viewer", Some(&read));
        let actual: Vec<_> = rows
            .iter()
            .map(|(message, receipt)| (message.id.as_str(), receipt.as_deref()))
            .collect();
        assert_eq!(actual, expected);
    }
    read.last_read_at = second.created_at;
    let history = [second];
    let rows = messages_with_receipt(&history, &[], "viewer", Some(&read));
    assert_eq!(rows[0].1.as_deref(), Some("Read"));
}
