use codex_history::RolloutEventMetadata;
use codex_protocol::ThreadId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::MessageFileEnvironment;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::security_risk::SecurityRiskScore;
use codex_protocol::user_input::UserInput;
use codex_rollout::CompactedItem;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use codex_utils_path_uri::LegacyAppPathString;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

use super::*;
use crate::protocol::v2::ThreadItemPayload;
use crate::protocol::v2::TurnError;

#[test]
fn projects_turn_lifecycle_without_prior_builder_state() {
    let client_turn_id = "caller:history-turn/01";
    let project_started = |client_turn_id| {
        project(RolloutItem::EventMsg(EventMsg::TurnStarted(
            TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".to_string(),
                client_turn_id,
                root_turn_id: Some("root-turn".into()),
                trace_id: None,
                started_at: Some(10),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            },
        )))
    };
    let completed = project(RolloutItem::EventMsg(EventMsg::TurnComplete(
        TurnCompleteEvent {
            root_turn_id: Some("root-turn".into()),
            turn_id: "turn-1".to_string(),
            client_turn_id: Some(client_turn_id.into()),
            last_agent_message: None,
            error: None,
            started_at: Some(10),
            completed_at: Some(20),
            duration_ms: Some(10_000),
            time_to_first_token_ms: None,
        },
    )));

    let mut started = ThreadHistoryChangeSet {
        changed_turns: vec![ThreadHistoryTurnMetadata {
            turn_id: "turn-1".into(),
            root_turn_id: Some("root-turn".into()),
            client_turn_id: None,
            status: TurnStatus::InProgress,
            error: None,
            started_at: Some(10),
            completed_at: None,
            duration_ms: None,
        }],
        ..Default::default()
    };
    assert_eq!(project_started(None), started);
    started.changed_turns[0].client_turn_id = Some(client_turn_id.into());
    assert_eq!(project_started(Some(client_turn_id.into())), started);
    assert_eq!(
        completed,
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "turn-1".to_string(),
                root_turn_id: Some("root-turn".into()),
                client_turn_id: Some(client_turn_id.into()),
                status: TurnStatus::Completed,
                error: None,
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_failed_turn_completion_as_snapshot() {
    let error = ErrorEvent {
        misalignment: None,
        message: "request failed".to_string(),
        codex_error_info: None,
    };

    let changes = project(RolloutItem::EventMsg {
        event: EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id: "turn-1".to_string(),
            client_turn_id: None,
            last_agent_message: None,
            error: Some(error),
            started_at: Some(10),
            completed_at: Some(20),
            duration_ms: Some(10_000),
            time_to_first_token_ms: None,
        }),
        metadata: Some(RolloutEventMetadata {
            rejected_audio_file_ids: vec!["file_rejected".into()],
            ..Default::default()
        }),
    });

    assert_eq!(
        changes,
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "turn-1".to_string(),
                root_turn_id: None,
                client_turn_id: None,
                status: TurnStatus::Failed,
                error: Some(TurnError {
                    misalignment: None,
                    message: "request failed".to_string(),
                    codex_error_info: None,
                    additional_details: None,
                }),
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }],
            ..Default::default()
        }
    );
}

#[test]
fn projects_completed_canonical_turn_items() {
    let thread_id = ThreadId::default();
    let user_item = TurnItem::UserMessage(UserMessageItem {
        id: "user-1".to_string(),
        client_id: None,
        content: vec![UserInput::Text {
            text: "hello".to_string(),
            text_elements: Vec::new(),
        }],
    });
    let agent_item = TurnItem::AgentMessage(AgentMessageItem {
        moderation: None,
        id: "agent-1".to_string(),
        content: vec![AgentMessageContent::Text {
            text: "done".to_string(),
        }],
        phase: None,
        memory_citation: None,
        delivery: None,
        questions: None,
        file_environment: Some(MessageFileEnvironment {
            environment_id: String::from("remote"),
            cwd: Some(LegacyAppPathString::from_string("/workspace/repo/src")),
            workspace_roots: vec![LegacyAppPathString::from_string("/workspace")],
        }),
        content_format: None,
        rendering: None,
    });

    let user_changes = project(item_completed(thread_id, "turn-1", user_item.clone()));
    let saved = serde_json::to_vec(&agent_item).unwrap();
    let agent_changes = project(item_completed(
        thread_id,
        "turn-1",
        serde_json::from_slice(&saved).unwrap(),
    ));

    assert_eq!(
        user_changes.changed_items,
        vec![ThreadHistoryItemChange {
            turn_id: "turn-1".to_string(),
            item: ThreadItem {
                payload: ThreadItemPayload::from(user_item),
                started_at_ms: Some(100),
                completed_at_ms: Some(123)
            }
        }]
    );
    assert_eq!(
        agent_changes.changed_items,
        vec![ThreadHistoryItemChange {
            turn_id: "turn-1".to_string(),
            item: ThreadItem {
                payload: ThreadItemPayload::from(agent_item),
                started_at_ms: Some(100),
                completed_at_ms: Some(123)
            }
        }]
    );
}

#[test]
fn foreign_saved_image_keeps_its_location_in_shared_history() {
    let cases: &[(&str, &str)] = if cfg!(windows) {
        &[("/work/a.png", "env://build/work/a.png")]
    } else {
        &[
            (r"C:\work\a.png", "env://build/C:/work/a.png"),
            ("//server/share/a.png", "env://build//server/share/a.png"),
        ]
    };
    for &(path, uri) in cases {
        for (owner, display) in [(Some(uri), None), (None, Some(path))] {
            let item: TurnItem = serde_json::from_value(serde_json::json!({
                "type": "Extension", "kind": "image_gen.generation",
                "id": "image", "status": "completed", "result": "",
                "savedPath": path, "savedPathUri": owner,
            }))
            .unwrap();
            let changes = project(item_completed(ThreadId::default(), "turn", item.clone()));
            let payload = ThreadItemPayload::from(item);
            assert_eq!(serde_json::to_value(&payload).unwrap()["savedPath"], path);
            assert_eq!(
                changes.changed_items[0].item.payload,
                ThreadItem::untimed(payload).payload
            );
            let cached = serde_json::to_value(&changes.changed_items[0].item.payload).unwrap();
            assert!(cached.get("savedPath").is_none());
            assert_eq!(cached["savedPathUri"], serde_json::json!(owner));
            assert_eq!(cached["savedPathDisplay"], serde_json::json!(display));
        }
    }
}

#[test]
fn projects_optional_completed_item_lifecycle_timestamps() {
    let item = TurnItem::UserMessage(UserMessageItem {
        id: "user-1".to_string(),
        client_id: None,
        content: Vec::new(),
    });

    for (started_at_ms, completed_at_ms, expected_completed_at_ms) in
        [(None, 123, Some(123)), (Some(100), 0, None)]
    {
        let changes = project(RolloutItem::EventMsg(EventMsg::ItemCompleted(
            ItemCompletedEvent {
                content_token_count: None,
                thread_id: ThreadId::default(),
                turn_id: "turn-1".to_string(),
                item: item.clone(),
                started_at_ms,
                completed_at_ms,
            },
        )));

        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "turn-1".to_string(),
                    item: ThreadItem {
                        payload: ThreadItemPayload::from(item.clone()),
                        started_at_ms,
                        completed_at_ms: expected_completed_at_ms
                    }
                }],
                ..Default::default()
            }
        );
    }
}

#[test]
fn ignores_legacy_abort_without_turn_id_and_context_only_records() {
    let aborted = project(RolloutItem::EventMsg(EventMsg::TurnAborted(
        TurnAbortedEvent {
            root_turn_id: None,
            turn_id: None,
            client_turn_id: None,
            reason: TurnAbortReason::Interrupted,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        },
    )));
    let compacted = project(RolloutItem::Compacted(Box::new(CompactedItem {
        message: String::new(),
        replacement_history: None,
        retained_context: None,
        guardian_history: None,
        mcp_resource_origins: None,
        window_number: None,
        first_window_id: None,
        previous_window_id: None,
        window_id: None,
        compaction_response_id: None,
        latest_token_usage_record: None,
        resume_metadata: None,
    })));
    let security_risk = project(RolloutItem::SecurityRiskScore(SecurityRiskScore {
        scores: BTreeMap::from([("action_risk".to_string(), 0.92)]),
        call_id: None,
        action: None,
        sampled_at: None,
    }));

    assert!(aborted.is_empty());
    assert!(compacted.is_empty());
    assert!(security_risk.is_empty());
}

#[test]
fn projects_identified_turn_aborts() {
    let client_turn_id = "caller:interrupted-turn/01";
    let changes = project(RolloutItem::EventMsg(EventMsg::TurnAborted(
        TurnAbortedEvent {
            root_turn_id: Some("root-turn".into()),
            turn_id: Some("turn-1".to_string()),
            client_turn_id: Some(client_turn_id.into()),
            reason: TurnAbortReason::Interrupted,
            error: None,
            started_at: Some(10),
            completed_at: Some(20),
            duration_ms: Some(10_000),
        },
    )));

    assert_eq!(
        changes,
        ThreadHistoryChangeSet {
            changed_turns: vec![ThreadHistoryTurnMetadata {
                turn_id: "turn-1".to_string(),
                root_turn_id: Some("root-turn".into()),
                client_turn_id: Some(client_turn_id.into()),
                status: TurnStatus::Interrupted,
                error: None,
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }],
            ..Default::default()
        }
    );
}

fn project(item: RolloutItem) -> ThreadHistoryChangeSet {
    project_rollout_line(&RolloutLine {
        timestamp: "2026-07-09T00:00:00.000Z".to_string(),
        ordinal: Some(7),
        item,
    })
}

fn item_completed(thread_id: ThreadId, turn_id: &str, item: TurnItem) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id,
        turn_id: turn_id.to_string(),
        item,
        started_at_ms: Some(100),
        completed_at_ms: 123,
    }))
}
