use super::super::ConversationMessage;
use super::super::MessageRole;
use super::super::export::EXTERNAL_SESSION_IMPORTED_MARKER;
use super::super::export::rollout_items_from_messages;
use super::*;
use codex_context_fragments::COMPACTION_SUMMARY_KIND;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ContextCompactedEvent;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::security_risk::SecurityRiskScore;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

#[test]
fn returns_the_missing_suffix_from_its_visible_boundary() {
    let history = rollout(&[(MessageRole::User, "first request")]);
    let source = rollout(&[
        (MessageRole::User, "first request"),
        (MessageRole::Assistant, "late answer"),
        (MessageRole::User, "follow-up request"),
    ]);

    let suffix = plan_append(&source, &history).expect("exact prefix should append");

    assert!(matches!(
        suffix.first(),
        Some(RolloutItem::EventMsg { event: EventMsg::AgentMessage(event), .. })
            if event.message == "late answer"
    ));
    assert_eq!(
        model_messages(&suffix),
        vec![
            (MessageRole::Assistant, "late answer"),
            (MessageRole::User, "follow-up request"),
        ]
    );
    assert!(!suffix.iter().any(|item| matches!(
        item,
        RolloutItem::EventMsg { event: EventMsg::AgentMessage(event), .. }
            if event.message == EXTERNAL_SESSION_IMPORTED_MARKER
    )));
}

#[test]
fn imported_summary_is_marked_as_compaction_output() {
    let items = rollout(&[
        (MessageRole::User, "first request"),
        (MessageRole::CompactSummary, "summary"),
    ]);
    let [summary] = items
        .iter()
        .find_map(|item| match item {
            RolloutItem::Compacted(checkpoint) => checkpoint.replacement_history.as_deref(),
            _ => None,
        })
        .expect("replacement history")
    else {
        panic!("expected one summary");
    };
    assert!(
        summary
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.compaction_output)
    );
    assert_eq!(
        summary
            .item
            .internal_chat_message_metadata_passthrough()
            .and_then(|metadata| metadata.content_item_kinds.as_deref())
            .and_then(|kinds| kinds.first())
            .map(ContentItemKind::as_str),
        Some(COMPACTION_SUMMARY_KIND)
    );
}

#[test]
fn sync_counts_a_pending_request_when_the_new_window_has_no_answer() {
    let pending = "pending request ".repeat(1_000);
    let messages = [
        (MessageRole::User, "old question"),
        (MessageRole::Assistant, "old answer"),
        (MessageRole::CompactSummary, "summary"),
        (MessageRole::User, &pending),
    ];
    let mut history = rollout(&messages[..3]);
    let source = rollout(&messages);
    let suffix = plan_append(&source, &history).expect("append pending request");
    history.extend(suffix);
    let expected = codex_utils_output_truncation::approx_tokens_from_byte_count_i64(
        i64::try_from("summary".len() + pending.len()).unwrap(),
    );
    assert_eq!(last_usage(&source), expected);
    assert_eq!(last_usage(&history), expected);
}

#[test]
fn matches_only_the_original_imported_checkpoint() {
    let source = rollout(&[
        (MessageRole::User, "first request"),
        (MessageRole::CompactSummary, "summary"),
        (MessageRole::User, "follow up"),
    ]);
    let mut history = rollout(&[
        (MessageRole::User, "first request"),
        (MessageRole::CompactSummary, "summary"),
    ]);
    assert!(plan_append(&source, &history).is_some());
    for item in &mut history {
        if let RolloutItem::Compacted(checkpoint) = item {
            checkpoint.replacement_history = None;
        }
    }
    assert!(plan_append(&source, &history).is_none());
}

#[test]
fn appending_to_a_legacy_import_counts_its_uncompacted_prefix() {
    let mut messages = [
        (MessageRole::User, "old user request"),
        (
            MessageRole::Assistant,
            "an old answer that still counts toward the legacy window",
        ),
        (MessageRole::User, "summary"),
        (MessageRole::Assistant, "new answer"),
    ];
    let mut legacy = rollout(&messages[..3]);
    let expected = rollout(&messages);
    messages[2].0 = MessageRole::CompactSummary;
    let source = rollout(&messages);

    let suffix = plan_append(&source, &legacy).expect("the old importer stored plain summaries");
    assert_eq!(
        model_messages(&suffix),
        vec![(MessageRole::Assistant, "new answer")]
    );
    legacy.extend(suffix);
    assert!(model_transcripts_match(&source, &legacy));
    assert_eq!(last_usage(&legacy), last_usage(&expected));
    assert!(last_usage(&source) < last_usage(&legacy));
}

#[test]
fn requires_a_strict_nonempty_model_prefix() {
    let history = rollout(&[(MessageRole::User, "first request")]);
    let source = rollout(&[
        (MessageRole::User, "first request"),
        (MessageRole::User, "follow-up request"),
    ]);
    assert!(plan_append(&history, &history).is_none());
    assert!(
        plan_append(
            &source,
            &rollout(&[(MessageRole::User, "rewritten request")])
        )
        .is_none()
    );

    let mut metadata_changed = history.clone();
    for item in &mut metadata_changed {
        if let RolloutItem::EventMsg {
            event: EventMsg::TurnStarted(event),
            ..
        } = item
        {
            event.turn_id = "different-turn-id".to_string();
            event.started_at = Some(9_999);
        }
    }
    let security_risk = RolloutItem::SecurityRiskScore(SecurityRiskScore {
        scores: BTreeMap::from([("action_risk".to_string(), 0.92)]),
        call_id: None,
        action: None,
        sampled_at: None,
    });
    metadata_changed.push(security_risk.clone());
    assert!(model_transcripts_match(&history, &metadata_changed));
    assert!(!model_transcripts_match(&source, &history));
    assert!(plan_append(&source, &metadata_changed).is_some());
    let mut source_with_security_risk = source.clone();
    source_with_security_risk.push(security_risk);
    assert!(plan_append(&source_with_security_risk, &metadata_changed).is_none());

    for event in [
        EventMsg::ContextCompacted(ContextCompactedEvent),
        EventMsg::ThreadRolledBack(ThreadRolledBackEvent { num_turns: 1 }),
    ] {
        let mut rewritten = history.clone();
        rewritten.push(RolloutItem::EventMsg(event));
        assert!(plan_append(&source, &rewritten).is_none());
    }
    let mut with_tool_call = history;
    with_tool_call.push(RolloutItem::ResponseItem(
        ResponseItem::FunctionCall {
            status: None,
            encrypted_content: None,
            id: None,
            name: "native_tool".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            encrypted_function_args: None,
            call_id: "native-call".to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    ));
    assert!(plan_append(&source, &with_tool_call).is_none());
}

fn last_usage(items: &[RolloutItem]) -> i64 {
    items
        .iter()
        .rev()
        .find_map(|item| match item.event_msg()? {
            EventMsg::TokenCount(event) => Some(event.info.as_ref()?.last_token_usage.total_tokens),
            _ => None,
        })
        .expect("token count")
}

fn rollout(messages: &[(MessageRole, &str)]) -> Vec<RolloutItem> {
    rollout_items_from_messages(
        messages
            .iter()
            .enumerate()
            .map(|(index, &(role, text))| ConversationMessage {
                role,
                text: text.to_string(),
                timestamp: Some(index as i64),
            })
            .collect(),
    )
}

fn model_messages(items: &[RolloutItem]) -> Vec<(MessageRole, &str)> {
    items
        .iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(response_item) => {
                let ResponseItem::Message { role, content, .. } = &response_item.item else {
                    return None;
                };
                match (role.as_str(), content.as_slice()) {
                    ("user", [ContentItem::InputText { text }]) => {
                        Some((MessageRole::User, text.as_str()))
                    }
                    ("assistant", [ContentItem::OutputText { text, .. }]) => {
                        Some((MessageRole::Assistant, text.as_str()))
                    }
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}
