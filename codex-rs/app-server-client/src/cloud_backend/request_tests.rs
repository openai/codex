#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn ordinary_multi_backend_resume_queries_cloud_interactive_threads_on_every_page() {
    // The mixed picker has no shared cwd/provider filter. It sends conventional
    // interactive source names, even when the connection belongs to Cloud.
    for (cursor, state_db_only, archived) in [(None, true, false), (Some("page-2"), false, true)] {
        let params = serde_json::from_value(json!({
            "currentAccountOnly": true,
            "cursor": cursor,
            "limit": 25,
            "sortKey": "updated_at",
            "modelProviders": [],
            "sourceKinds": ["cli", "vscode"],
            "archived": archived,
            "useStateDbOnly": state_db_only,
        }))
        .unwrap();
        let query = thread_list_query(params).unwrap();
        assert_eq!(query.cursor.as_deref(), cursor);
        assert_eq!(query.limit, Some(25));
        assert_eq!(query.archived, archived);
        assert!(matches!(query.sort_key, cloud::ThreadSortKey::UpdatedAt));
        assert!(matches!(
            query.sort_direction,
            cloud::ThreadSortDirection::Desc
        ));
        assert!(query.originators.is_empty());
    }
}

#[test]
fn unsupported_filters_do_not_return_unrelated_cloud_rows() {
    for filter in [
        json!({"sourceKinds": ["exec"]}),
        json!({"attachedToThreadId": "other"}),
        json!({"modelProviders": ["other"]}),
        json!({"sectionId": "other"}),
        json!({"sortKey": "section_position"}),
        json!({"sortKey": "section_position", "sectionId": "s", "includedThreadIds": []}),
    ] {
        let params = serde_json::from_value(filter).unwrap();
        assert!(thread_list_query(params).is_err());
    }
}

#[test]
fn named_cloud_sections_default_to_ascending_position() {
    let params =
        serde_json::from_value(json!({"sortKey": "section_position", "sectionId": "pins"}))
            .unwrap();
    let query = thread_list_query(params).unwrap();
    assert!(matches!(query.sort_key, cloud::ThreadSortKey::SectionPosition(id) if id == "pins"));
    assert!(matches!(
        query.sort_direction,
        cloud::ThreadSortDirection::Asc
    ));
}

fn message() -> protocol::TurnStartParams {
    let text = |text: &str| protocol::UserInput::Text {
        text: text.to_owned(),
        text_elements: Vec::new(),
    };
    protocol::TurnStartParams {
        thread_id: "thread-a".into(),
        client_user_message_id: Some("submission-a".into()),
        turn_trigger: Some("safety_recourse_follow_up".into()),
        input: vec![text("one"), text("two")],
        ..Default::default()
    }
}

#[test]
fn user_input_uses_stable_id_and_the_existing_cloud_configuration() {
    let request = cloud_message(message()).unwrap();
    assert_eq!(request.thread_id, "thread-a");
    assert_eq!(request.client_user_message_id, "submission-a");
    assert_eq!(
        request.input,
        vec![cloud::UserMessageInput::Text {
            text: "one\ntwo".into(),
            text_elements: Vec::new(),
        }]
    );
    assert_eq!(
        request.turn_trigger.as_deref(),
        Some("safety_recourse_follow_up")
    );
    assert!(matches!(request.mode, cloud::SubmissionMode::StartIfIdle));
    assert!(!request.shared_access);
    assert_eq!(request.service_tier, None);

    for (tier, expected) in [("ultrafast", Some("ultrafast")), ("default", None)] {
        let request = cloud_message(protocol::TurnStartParams {
            turn_trigger: Some("user".into()),
            service_tier: Some(Some(tier.into())),
            ..message()
        })
        .unwrap();
        assert_eq!(request.service_tier, Some(expected.map(str::to_owned)));
    }

    for tier in ["default", "priority"] {
        assert!(
            cloud_message(protocol::TurnStartParams {
                service_tier_for_turn: Some(tier.into()),
                ..message()
            })
            .is_err()
        );
    }
    assert!(
        cloud_message(protocol::TurnStartParams {
            client_user_message_id: None,
            ..message()
        })
        .is_err()
    );
}

#[test]
fn cloud_exec_can_override_only_effort_on_turn_start() {
    let mut params = message();
    params.turn_trigger = Some("exec".into());
    assert_eq!(cloud_message(params.clone()).unwrap().effort, None);
    params.effort = Some(codex_protocol::openai_models::ReasoningEffort::High);
    let request = cloud_message(params.clone()).unwrap();
    assert_eq!(request.turn_trigger.as_deref(), Some("exec"));
    assert_eq!(request.effort.as_deref(), Some("high"));
    params.model = Some("another-model".into());
    assert!(cloud_message(params).is_err());
}

#[test]
fn image_submission_keeps_attachment_markers_and_input_order() {
    let label = "[Image #1]";
    let request = cloud_message(protocol::TurnStartParams {
        input: vec![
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
        ],
        ..message()
    })
    .unwrap();

    assert_eq!(
        request.input,
        vec![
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
        ]
    );
}

#[test]
fn duplicate_and_queued_admissions_never_invent_a_running_turn() {
    for outcome in [
        cloud::AdmissionOutcome::Duplicate { turn_id: None },
        cloud::AdmissionOutcome::Duplicate {
            turn_id: Some("completed-or-running".into()),
        },
        cloud::AdmissionOutcome::Queued {
            submission_id: "queued".into(),
        },
    ] {
        assert!(
            admitted_turn(outcome)
                .unwrap_err()
                .to_string()
                .contains("already accepted")
        );
    }
}

#[test]
fn admission_receipts_preserve_server_turns_and_duplicate_identity() -> Result<()> {
    let turn = |id: &str, status| cloud::TurnSummary {
        id: id.into(),
        status,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    for (outcome, expected) in [
        (
            cloud::AdmissionOutcome::Started(turn("u", cloud::TurnStatus::InProgress)),
            ("started", "u", protocol::TurnStatus::InProgress),
        ),
        (
            cloud::AdmissionOutcome::Steered(turn("v", cloud::TurnStatus::Completed)),
            ("steered", "v", protocol::TurnStatus::Completed),
        ),
    ] {
        let (kind, turn) = match admitted_message(outcome)? {
            CloudUserMessageReceipt::Started(turn) => ("started", turn),
            CloudUserMessageReceipt::Steered(turn) => ("steered", turn),
            CloudUserMessageReceipt::Duplicate { .. } => panic!("expected a turn"),
        };
        assert_eq!((kind, turn.id.as_str(), turn.status), expected);
    }
    for turn_id in [None, Some("original".into())] {
        let CloudUserMessageReceipt::Duplicate { turn_id: actual } =
            admitted_message(cloud::AdmissionOutcome::Duplicate {
                turn_id: turn_id.clone(),
            })?
        else {
            panic!("a duplicate must not become a running turn");
        };
        assert_eq!(actual, turn_id);
    }
    Ok(())
}

#[test]
fn only_bound_builtin_mentions_select_files_once() {
    let uri = "skill://system/system_one/review";
    let link = format!("[$review]({uri})");
    let input = protocol::UserInput::Text {
        text: format!("{link} [$review](skill://system/system_two/review)"),
        text_elements: vec![protocol::TextElement::new(
            protocol::ByteRange {
                start: 0,
                end: link.len(),
            },
            Some("$review".into()),
        )],
    };
    assert_eq!(
        selected_builtin_skills(&[input.clone(), input]),
        vec![uri.to_owned()]
    );
}
