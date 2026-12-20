#![cfg(test)]
//! Covers the user receipt and final assistant message presented by Cloud.
use super::*;
use pretty_assertions::assert_eq;

#[test]
fn receipt_preserves_submission_identity_image_and_app_mention() {
    let label = "[Image #1]";
    let actual = item_summary(cloud::ItemSummary::UserMessage {
        id: "item-1".into(),
        client_id: Some("submission-1".into()),
        content: vec![
            cloud::UserMessageInput::Image {
                image: cloud::ImageReference::FileId("file-synthetic".into()),
                detail: Some(cloud::ImageDetail::High),
            },
            cloud::UserMessageInput::Text {
                text: format!("{label} describe"),
                text_elements: vec![cloud::UserMessageTextElement {
                    start: 0,
                    end: label.len(),
                    placeholder: Some(label.into()),
                }],
            },
            cloud::UserMessageInput::Mention {
                name: "Example App".into(),
                path: "app://connector_example".into(),
            },
        ],
    });
    assert_eq!(
        actual,
        Some(protocol::ThreadItem::untimed(
            protocol::ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: Some("submission-1".into()),
                content: vec![
                    protocol::UserInput::Image {
                        image: protocol::ImageReference::File {
                            file_id: "file-synthetic".into(),
                        },
                        detail: Some(ImageDetail::High),
                    },
                    protocol::UserInput::Text {
                        text: format!("{label} describe"),
                        text_elements: vec![protocol::TextElement::new(
                            protocol::ByteRange {
                                start: 0,
                                end: label.len(),
                            },
                            Some(label.into()),
                        )],
                    },
                    protocol::UserInput::Mention {
                        name: "Example App".into(),
                        path: "app://connector_example".into(),
                    },
                ],
            },
        ))
    );
}

#[test]
fn completed_reply_preserves_message_metadata_and_executor_paths() -> Result<()> {
    let item = cloud::ItemSummary::AgentMessage {
        id: "reply".into(),
        text: "Choose one".into(),
        phase: Some(cloud::AgentMessagePhase::FinalAnswer),
        file_environment: Some(cloud::MessageFileEnvironment {
            environment_id: String::from("remote"),
            workspace_roots: vec![String::from(r"C:\analysis"), String::from(r"D:\charts")],
            cwd: Some(String::from(r"D:\charts\reports")),
        }),
        questions: Some(vec![cloud::AgentQuestion {
            title: "Which?".into(),
            options: Some(vec!["One".into(), "Two".into()]),
        }]),
    };
    let update = cloud::TranscriptUpdate::ItemCompleted(cloud::ItemLifecycle {
        turn_id: "turn".into(),
        at_ms: 45,
        item,
    });
    let Some(protocol::ServerNotification::ItemCompleted(actual)) =
        transcript("thread".into(), update)?
    else {
        panic!("expected a completed message");
    };
    assert_eq!(
        actual,
        protocol::ItemCompletedNotification::new(
            "thread".into(),
            "turn".into(),
            protocol::ThreadItemPayload::AgentMessage {
                file_environment: Some(protocol::MessageFileEnvironment {
                    environment_id: String::from("remote"),
                    workspace_roots: vec![
                        LegacyAppPathString::from_string(r"C:\analysis"),
                        LegacyAppPathString::from_string(r"D:\charts"),
                    ],
                    cwd: Some(LegacyAppPathString::from_string(r"D:\charts\reports")),
                }),
                moderation: None,
                id: "reply".into(),
                text: "Choose one".into(),
                phase: Some(MessagePhase::FinalAnswer),
                memory_citation: None,
                delivery: None,
                questions: Some(vec![protocol::AsyncUserInputQuestion {
                    title: "Which?".into(),
                    options: Some(vec!["One".into(), "Two".into()]),
                }]),
                intelligent_ui: None,
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 45
        )
    );
    Ok(())
}

#[test]
fn unknown_completion_status_still_finishes_the_matching_turn() -> Result<()> {
    let summary = cloud::TurnSummary {
        id: "turn".into(),
        status: cloud::TurnStatus::Unknown(99),
        started_at: Some(1),
        completed_at: Some(2),
        duration_ms: Some(1_000),
        error: None,
    };
    let update = cloud::TranscriptUpdate::TurnCompleted(summary);
    let Some(protocol::ServerNotification::TurnCompleted(actual)) =
        transcript("thread".into(), update)?
    else {
        panic!("expected a terminal turn notification");
    };
    assert_eq!(actual.thread_id, "thread");
    assert_eq!(actual.turn.id, "turn");
    assert_eq!(actual.turn.status, protocol::TurnStatus::Failed);
    assert_eq!(
        actual.turn.error.unwrap().message,
        "The cloud returned an unsupported turn status."
    );
    Ok(())
}
