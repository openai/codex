#![cfg(test)]

use super::*;
use crate::protocol::v2::AgentMessageDeltaNotification;
use crate::protocol::v2::CommandExecutionOutputDeltaNotification;
use crate::protocol::v2::CommandExecutionSource;
use crate::protocol::v2::CommandExecutionStatus;
use crate::protocol::v2::FileChangePatchUpdatedNotification;
use crate::protocol::v2::FileUpdateChange;
use crate::protocol::v2::FunctionCallOutputKind;
use crate::protocol::v2::ItemCompletedNotification;
use crate::protocol::v2::PatchApplyStatus;
use crate::protocol::v2::PatchChangeKind;
use crate::protocol::v2::PlanDeltaNotification;
use crate::protocol::v2::ReasoningSummaryPartAddedNotification;
use crate::protocol::v2::ReasoningSummaryTextDeltaNotification;
use crate::protocol::v2::ReasoningTextDeltaNotification;
use crate::protocol::v2::TurnCompletedNotification;
use crate::protocol::v2::TurnStartedNotification;
use crate::protocol::v2::TurnStatus;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_utils_path_uri::LegacyAppPathString;
use pretty_assertions::assert_eq;

#[test]
fn snapshots_include_accumulated_agent_message_text() {
    let mut state = started_state();
    state.observe(&ServerNotification::ItemStarted(started(agent_message(
        "message-1",
        "",
    ))));
    state.observe(&ServerNotification::AgentMessageDelta(
        AgentMessageDeltaNotification {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "message-1".to_string(),
            delta: "hello".to_string(),
            delta_encoded: None,
        },
    ));

    assert_eq!(
        state.in_progress_items(),
        vec![started(agent_message("message-1", "hello"))]
    );
}

#[test]
fn command_output_snapshot_keeps_the_latest_twenty_thousand_characters() {
    let mut state = started_state();
    state.observe(&ServerNotification::ItemStarted(started(command(
        "command-1",
    ))));
    for delta in ["界".repeat(20_010), "β".to_string()] {
        state.observe(&ServerNotification::CommandExecutionOutputDelta(
            CommandExecutionOutputDeltaNotification {
                thread_id: "thread-1".to_string(),
                turn_id: "turn-1".to_string(),
                item_id: "command-1".to_string(),
                delta,
            },
        ));
    }

    let in_progress_items = state.in_progress_items();
    let [item] = in_progress_items.as_slice() else {
        panic!("expected one in-progress item");
    };
    let ThreadItemPayload::CommandExecution {
        aggregated_output, ..
    } = &item.item.payload
    else {
        panic!("expected a command item");
    };
    let expected = format!("{TRUNCATED_OUTPUT_PREFIX}{}β", "界".repeat(19_999));
    assert_eq!(aggregated_output.as_deref(), Some(expected.as_str()));
}

/// A reconnect sees only unfinished work and never mistakes it for a complete turn.
#[test]
fn replay_only_drops_completed_items() {
    let mut state = LiveThreadProjection::in_progress_items_only();
    let running = started(command("cmd"));
    let mut active = turn("turn-1", TurnStatus::InProgress);
    active.items = vec![
        completed(agent_message("old", "done")).item,
        running.item.clone(),
    ];
    state.observe(&ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread-1".into(),
        turn: active,
    }));
    let message = started(agent_message("answer", "working"));
    state.observe(&ServerNotification::ItemStarted(message));
    state.observe(&ServerNotification::ItemCompleted(completed(
        agent_message("answer", "done"),
    )));

    assert_eq!(
        state.in_progress_items().as_slice(),
        std::slice::from_ref(&running)
    );
    assert_eq!(
        state
            .current_turn
            .as_ref()
            .expect("current turn")
            .turn
            .items,
        [running.item]
    );
    assert_eq!(
        state.current_turn_snapshot(TurnItemsView::Full),
        Some(Turn {
            items_view: TurnItemsView::NotLoaded,
            ..turn("turn-1", TurnStatus::InProgress)
        })
    );
}

/// Completing an early item must not send later deltas to the wrong item in a long turn.
#[test]
fn replay_preserves_item_order_after_removal() {
    let mut state = LiveThreadProjection::in_progress_items_only();
    state.observe(&ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread-1".into(),
        turn: turn("turn-1", TurnStatus::InProgress),
    }));
    for id in 0..64 {
        state.observe(&ServerNotification::ItemStarted(started(agent_message(
            &id.to_string(),
            "",
        ))));
    }
    state.observe(&ServerNotification::ItemCompleted(
        ItemCompletedNotification::new(
            "thread-1".into(),
            "turn-1".into(),
            agent_message("0", "done"),
            Some(100),
            /*completed_at_ms*/ 0,
        ),
    ));
    state.observe(&ServerNotification::AgentMessageDelta(
        AgentMessageDeltaNotification {
            thread_id: "thread-1".into(),
            turn_id: "turn-1".into(),
            item_id: "63".into(),
            delta: "last".into(),
            delta_encoded: None,
        },
    ));
    let items = state.in_progress_items();
    assert_eq!(items.len(), 63);
    assert_eq!(items[0].item.id(), "1");
    assert_eq!(items[62], started(agent_message("63", "last")));
}

/// A late event from the previous turn must neither revive its command nor clear the new turn.
#[test]
fn replay_only_includes_the_current_turn() {
    let mut state = started_state();
    let previous = started(command("cmd"));
    state.observe(&ServerNotification::ItemStarted(previous.clone()));
    state.observe(&ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread-1".into(),
        turn: turn("turn-2", TurnStatus::InProgress),
    }));
    let mut current = started(agent_message("message", "partial"));
    current.turn_id = "turn-2".into();
    state.observe(&ServerNotification::ItemStarted(current.clone()));
    state.observe(&turn_completed(TurnStatus::Interrupted));
    state.observe(&ServerNotification::ItemStarted(previous));
    assert_eq!(state.in_progress_items(), [current]);
}

#[test]
fn live_summary_keeps_an_opening_delivery_across_a_steer() {
    let mut state = started_state();
    let delivery = completed(ThreadItemPayload::FunctionCallOutput {
        id: "prompt".into(),
        name: "assign".into(),
        namespace: None,
        kind: Some(FunctionCallOutputKind::Delegation),
        is_steer: false,
        output: FunctionCallOutputBody::Text("Check the build.".into()),
    });
    for item in [
        completed(ThreadItemPayload::ContextCompaction {
            id: "compact".into(),
        }),
        delivery.clone(),
        completed(ThreadItemPayload::UserMessage {
            id: "steer".into(),
            client_id: None,
            content: Vec::new(),
        }),
    ] {
        state.observe(&ServerNotification::ItemCompleted(item));
    }
    let summary = state.current_turn_snapshot(TurnItemsView::Summary).unwrap();
    assert_eq!(summary.items, [delivery.item]);
}

#[test]
fn summary_requires_a_nonblank_string_for_marked_prompts() {
    let content =
        FunctionCallOutputBody::ContentItems(vec![FunctionCallOutputContentItem::InputText {
            text: "Check the build.".into(),
        }]);
    for (output, visible) in [
        (
            FunctionCallOutputBody::Text("Check the build.".into()),
            true,
        ),
        (FunctionCallOutputBody::Text("  ".into()), false),
        (content, false),
    ] {
        let item = ThreadItemPayload::FunctionCallOutput {
            id: "output".into(),
            name: "assign".into(),
            namespace: None,
            kind: Some(FunctionCallOutputKind::Delegation),
            is_steer: false,
            output,
        };
        assert_eq!(TurnItemsView::is_delivered_prompt(&item), visible);
    }
}

/// Live summaries keep the first user message and latest answer only while the turn is open.
#[test]
fn live_snapshot_selects_items_and_clears_on_completion() {
    let mut state = LiveThreadProjection::all_items();
    assert_eq!(state.current_turn_snapshot(TurnItemsView::Summary), None);
    let active = Turn {
        client_turn_id: Some("client".into()),
        root_turn_id: Some("root".into()),
        ..turn("turn-1", TurnStatus::InProgress)
    };
    state.observe(&ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread-1".into(),
        turn: active.clone(),
    }));
    let user = |id: &str| ThreadItemPayload::UserMessage {
        id: id.into(),
        client_id: None,
        content: Vec::new(),
    };
    let first = completed(user("first"));
    let answer = completed(agent_message("answer", "answer"));
    for item in [
        first.clone(),
        completed(user("steering")),
        completed(agent_message("draft", "draft")),
        answer.clone(),
        completed(ThreadItemPayload::Reasoning {
            id: "reasoning".into(),
            summary: Vec::new(),
            content: vec!["omitted".repeat(1024)],
        }),
    ] {
        state.observe(&ServerNotification::ItemCompleted(item));
    }
    assert_eq!(
        state.current_turn_snapshot(TurnItemsView::Summary),
        Some(Turn {
            items: vec![first.item, answer.item],
            items_view: TurnItemsView::Summary,
            ..active.clone()
        })
    );
    assert_eq!(
        state.current_turn_snapshot(TurnItemsView::NotLoaded),
        Some(Turn {
            items_view: TurnItemsView::NotLoaded,
            ..active
        })
    );
    state.observe(&ServerNotification::ItemStarted(started(command("cmd"))));
    state.observe(&turn_completed(TurnStatus::Completed));
    assert!(state.in_progress_items().is_empty());
    assert_eq!(state.current_turn_snapshot(TurnItemsView::Summary), None);
}

#[test]
fn snapshots_include_plan_reasoning_and_file_change_updates() {
    let mut state = started_state();
    for payload in [
        ThreadItemPayload::Plan {
            id: "plan-1".to_string(),
            text: String::new(),
        },
        ThreadItemPayload::Reasoning {
            id: "reasoning-1".to_string(),
            summary: Vec::new(),
            content: Vec::new(),
        },
        ThreadItemPayload::FileChange {
            id: "file-1".to_string(),
            changes: Vec::new(),
            status: PatchApplyStatus::InProgress,
        },
    ] {
        state.observe(&ServerNotification::ItemStarted(started(payload)));
    }
    state.observe(&ServerNotification::PlanDelta(PlanDeltaNotification {
        thread_id: "thread-1".to_string(),
        turn_id: "turn-1".to_string(),
        item_id: "plan-1".to_string(),
        delta: "step one".to_string(),
    }));
    for summary_index in [1024, 2] {
        state.observe(&ServerNotification::ReasoningSummaryPartAdded(
            ReasoningSummaryPartAddedNotification {
                thread_id: "thread-1".to_string(),
                turn_id: "turn-1".to_string(),
                item_id: "reasoning-1".to_string(),
                summary_index,
            },
        ));
    }
    state.observe(&ServerNotification::ReasoningSummaryTextDelta(
        ReasoningSummaryTextDeltaNotification {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "reasoning-1".to_string(),
            delta: "summary".to_string(),
            summary_index: 1,
        },
    ));
    state.observe(&ServerNotification::ReasoningTextDelta(
        ReasoningTextDeltaNotification {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "reasoning-1".to_string(),
            delta: "details".to_string(),
            content_index: 0,
        },
    ));
    let changes = vec![FileUpdateChange {
        path_uri: None,
        path: "src/main.rs".to_string(),
        kind: PatchChangeKind::Update {
            move_path: None,
            move_path_uri: None,
        },
        diff: "+updated".to_string(),
    }];
    state.observe(&ServerNotification::FileChangePatchUpdated(
        FileChangePatchUpdatedNotification {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "file-1".to_string(),
            changes: changes.clone(),
        },
    ));

    assert_eq!(
        state
            .current_turn_snapshot(TurnItemsView::Full)
            .expect("current turn")
            .items
            .into_iter()
            .map(|item| item.payload)
            .collect::<Vec<_>>(),
        vec![
            ThreadItemPayload::Plan {
                id: "plan-1".to_string(),
                text: "step one".to_string(),
            },
            ThreadItemPayload::Reasoning {
                id: "reasoning-1".to_string(),
                summary: vec![String::new(), "summary".to_string(), String::new()],
                content: vec!["details".to_string()],
            },
            ThreadItemPayload::FileChange {
                id: "file-1".to_string(),
                changes,
                status: PatchApplyStatus::InProgress,
            },
        ]
    );
}

#[test]
fn corrected_agent_message_text_is_not_evicted() {
    let mut state = started_state();
    state.set_completed_agent_message_retention(CompletedAgentMessageRetention::KeepLatestText);
    for (id, text) in [
        ("a", "old"),
        ("b", "draft"),
        ("b", "corrected"),
        ("c", "latest"),
    ] {
        state.observe(&ServerNotification::ItemCompleted(completed(
            agent_message(id, text),
        )));
    }
    assert_eq!(
        state.evicted_agent_message_ids(),
        HashSet::from(["a".to_string()])
    );
    assert_eq!(
        state
            .current_turn_snapshot(TurnItemsView::Full)
            .expect("current turn")
            .items,
        vec![
            completed(agent_message("a", "")).item,
            completed(agent_message("b", "corrected")).item,
            completed(agent_message("c", "latest")).item
        ]
    );
    state.observe(&ServerNotification::ItemCompleted(completed(
        agent_message("a", "restored"),
    )));
    assert!(state.evicted_agent_message_ids().is_empty());
}

fn started(payload: ThreadItemPayload) -> ItemStartedNotification {
    ItemStartedNotification::new(
        "thread-1".to_string(),
        "turn-1".to_string(),
        payload,
        /*started_at_ms*/ 100,
    )
}

fn completed(payload: ThreadItemPayload) -> ItemCompletedNotification {
    ItemCompletedNotification::new(
        "thread-1".to_string(),
        "turn-1".to_string(),
        payload,
        /*started_at_ms*/ None,
        /*completed_at_ms*/ 200,
    )
}

fn turn_completed(status: TurnStatus) -> ServerNotification {
    ServerNotification::TurnCompleted(TurnCompletedNotification {
        thread_id: "thread-1".to_string(),
        turn: turn("turn-1", status),
    })
}

fn started_state() -> LiveThreadProjection {
    let mut state = LiveThreadProjection::all_items();
    state.observe(&ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: "thread-1".to_string(),
        turn: turn("turn-1", TurnStatus::InProgress),
    }));
    state
}

fn turn(id: &str, status: TurnStatus) -> Turn {
    Turn {
        id: id.to_string(),
        client_turn_id: None,
        root_turn_id: None,
        items: Vec::new(),
        items_view: TurnItemsView::Full,
        status,
        error: None,
        started_at: Some(1),
        completed_at: None,
        duration_ms: None,
    }
}

fn agent_message(id: &str, text: &str) -> ThreadItemPayload {
    ThreadItemPayload::AgentMessage {
        moderation: None,
        id: id.to_string(),
        text: text.to_string(),
        phase: None,
        memory_citation: None,
        delivery: None,
        questions: None,
        file_environment: None,
        intelligent_ui: None,
    }
}

fn command(id: &str) -> ThreadItemPayload {
    ThreadItemPayload::CommandExecution {
        sandbox_type: None,
        executor_environment_id: None,
        model_context: None,
        id: id.to_string(),
        plugin_id: None,
        script_path: None,
        command: "sleep 60".to_string(),
        cwd: LegacyAppPathString::from_string("/tmp"),
        process_id: None,
        source: CommandExecutionSource::Agent,
        status: CommandExecutionStatus::InProgress,
        command_actions: Vec::new(),
        aggregated_output: None,
        exit_code: None,
        duration_ms: None,
    }
}
