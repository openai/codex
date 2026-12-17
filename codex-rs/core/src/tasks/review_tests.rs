//! A formatted review reply can inherit a file location only from its source message.

use super::*;
use crate::session::tests::make_session_and_context_with_rx;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_utils_path_uri::LegacyAppPathString;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn formatted_review_uses_the_file_environment_of_the_matching_reply() {
    let (delegate, turn, events) = make_session_and_context_with_rx().await;
    let (session, ctx, output) = make_session_and_context_with_rx().await;
    let location = MessageFileEnvironment {
        environment_id: String::from("review-computer"),
        workspace_roots: vec![LegacyAppPathString::from_string("/workspace")],
        cwd: Some(LegacyAppPathString::from_string("/workspace/src")),
    };
    let rendered = "See [the chart](./chart.png)";
    let raw = serde_json::to_string(&ReviewOutputEvent {
        findings: Vec::new(),
        overall_correctness: String::from("patch is correct"),
        overall_explanation: String::from(rendered),
        overall_confidence_score: 1.0,
    })
    .unwrap();

    for (text, expected) in [
        (raw.as_str(), Some(location.clone())),
        ("Earlier comment", None),
    ] {
        delegate
            .emit_turn_item_completed(
                &turn,
                TurnItem::AgentMessage(AgentMessageItem {
                    id: String::from("delegate-reply"),
                    content: vec![AgentMessageContent::Text {
                        text: String::from(text),
                    }],
                    file_environment: Some(location.clone()),
                    phase: None,
                    moderation: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                }),
            )
            .await;
        delegate
            .send_event(
                &turn,
                EventMsg::TurnComplete(TurnCompleteEvent {
                    turn_id: turn.sub_id.clone(),
                    last_agent_message: Some(raw.clone()),
                    root_turn_id: None,
                    client_turn_id: None,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                }),
            )
            .await;

        let reply = process_review_events(session.clone(), ctx.clone(), events.clone()).await;
        exit_review_mode(session.clone(), reply, ctx.clone()).await;

        let mut replies = Vec::new();
        while let Ok(event) = output.try_recv() {
            match event.msg {
                EventMsg::ItemStarted(ItemStartedEvent {
                    item: TurnItem::AgentMessage(item),
                    ..
                }) => {
                    replies.push(("started", agent_message_text(&item), item.file_environment));
                }
                EventMsg::ItemCompleted(ItemCompletedEvent {
                    item: TurnItem::AgentMessage(item),
                    ..
                }) => {
                    replies.push((
                        "completed",
                        agent_message_text(&item),
                        item.file_environment,
                    ));
                }
                EventMsg::AgentMessage(message) => {
                    replies.push(("legacy", message.message, message.file_environment));
                }
                _ => {}
            }
        }
        assert_eq!(
            replies,
            ["started", "completed", "legacy"].map(|kind| (
                kind,
                rendered.to_owned(),
                expected.clone()
            ))
        );
    }
}
