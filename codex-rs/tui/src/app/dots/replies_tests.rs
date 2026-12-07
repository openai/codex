#![cfg(test)]

use super::*;
use crate::dot::live::Update;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn reply_refresh_reaches_a_displaced_message_after_a_gap_or_cursor_expiry() -> Result<()> {
    let page = |range: std::ops::RangeInclusive<u8>, text| {
        let items: Vec<_> = range.map(|n| json!({
            "id": n.to_string(), "role":"user", "created_at":format!("2026-10-24T00:00:{n:02}Z"),
            "content":{"text":text}
        })).collect();
        serde_json::from_value(json!({"items":items}))
    };
    let receive = |history: &mut ReplyThreadHistory, page| {
        for message in history.receive(Ok(page)) {
            history
                .replies
                .insert(message.id.clone(), Arc::new(message));
        }
    };
    for gap in [true, false] {
        let mut history = ReplyThreadHistory::new("root".into());
        history.open(/*around*/ None);
        assert!(history.take_next_read().unwrap().before.is_none());
        receive(&mut history, page(1..=20, "original")?);
        assert_eq!(history.before.as_deref(), Some("1"));
        history.observe(&Update::Changed("1".into()));
        assert_eq!(
            history.take_next_read().unwrap().before.as_deref(),
            Some("2")
        );
        assert!(history.take_next_read().is_none());
        if gap {
            history.observe(&Update::Subscribed { gap });
        } else {
            history.receive(Err(ResponseError(StatusCode::BAD_REQUEST).into()));
        }
        for (cursor, range) in [(None, 23..=42), (Some("23"), 3..=22), (Some("3"), 1..=1)] {
            assert_eq!(history.take_next_read().unwrap().before.as_deref(), cursor);
            receive(&mut history, page(range, "edited")?);
        }
        assert_eq!(history.replies["1"].content.text.as_deref(), Some("edited"));
        assert!(history.take_next_read().is_none());
        assert!(!history.replies.contains_key("2"));
    }
    Ok(())
}
