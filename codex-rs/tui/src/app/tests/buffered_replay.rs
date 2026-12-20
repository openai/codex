//! Real buffered notifications must use finalized rendering without losing live stream tails.

use super::*;
use crate::chatwidget::tests::helpers::normalize_snapshot_paths;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ItemStartedNotification;
use codex_app_server_protocol::ReasoningSummaryTextDeltaNotification;
use codex_app_server_protocol::ThreadItem;
use pretty_assertions::assert_eq;

fn delta(thread: &str, turn: &str, item: &str) -> ServerNotification {
    ServerNotification::AgentMessageDelta(AgentMessageDeltaNotification {
        thread_id: thread.into(),
        turn_id: turn.into(),
        item_id: item.into(),
        delta: "Partial **answer**\n".into(),
        delta_encoded: None,
    })
}

fn completed(thread: &str) -> ServerNotification {
    ServerNotification::ItemCompleted(ItemCompletedNotification::new(
        thread.into(),
        "turn".into(),
        ThreadItemPayload::AgentMessage {
            file_environment: None,
            moderation: None,
            id: "answer".into(),
            text: "Final **answer**".into(),
            phase: None,
            memory_citation: None,
            delivery: None,
            questions: None,
            intelligent_ui: None,
        },
        /*started_at_ms*/ None,
        /*completed_at_ms*/ 0,
    ))
}

#[tokio::test]
async fn refreshed_active_reasoning_accepts_later_deltas_and_complete_summary() {
    check_reasoning_replay(/*attached*/ false, "First heading").await;
    check_reasoning_replay(/*attached*/ true, "First heading").await;
}

async fn check_reasoning_replay(attached: bool, heading: &str) {
    for (refresh, refreshed_item_is_partial, capacity, voice_handoff) in [
        (true, false, 1, false),
        (true, true, 1, false),
        (false, false, 8, false),
        (false, false, 1, false),
        (true, false, 1, true),
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let thread_id = ThreadId::new();
        let session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
        let mut turn = test_turn("reasoning-turn", TurnStatus::InProgress, Vec::new());
        let channel =
            ThreadEventChannel::new_with_session(capacity, session.clone(), vec![turn.clone()]);
        {
            let mut store = channel.store.lock().await;
            store.push_notification(ServerNotification::ItemStarted(
                ItemStartedNotification::new(
                    thread_id.to_string(),
                    turn.id.clone(),
                    ThreadItemPayload::Reasoning {
                        id: "reasoning".into(),
                        summary: vec!["**First heading**".into()],
                        content: Vec::new(),
                    },
                    /*started_at_ms*/ 0,
                ),
            ));
            store.push_notification(ServerNotification::ReasoningSummaryTextDelta(
                ReasoningSummaryTextDeltaNotification {
                    thread_id: thread_id.to_string(),
                    turn_id: turn.id.clone(),
                    item_id: "reasoning".into(),
                    delta: "\nOriginal analysis paragraph".into(),
                    summary_index: 0,
                },
            ));
            assert_eq!(store.buffer.len(), capacity.min(/*other*/ 2));
            if voice_handoff {
                store.push_notification(ServerNotification::ItemStarted(ItemStartedNotification::new(thread_id.to_string(), turn.id.clone(), ThreadItemPayload::UserMessage {
                        id: "voice-handoff".into(),
                        client_id: None,
                        content: vec![AppServerUserInput::Text {
                            text: "<realtime_delegation><input>spoken follow-up</input></realtime_delegation>".into(),
                            text_elements: Vec::new(),
                        }],
                    }, /*started_at_ms*/ 0)));
            }
        }
        let mut snapshot = channel.store.lock().await.snapshot();
        app.threads.thread_event_channels.insert(thread_id, channel);
        if attached {
            app.bind_thread_view(Some(thread_id));
        }
        if refreshed_item_is_partial {
            turn.items
                .push(ThreadItem::untimed(ThreadItemPayload::Reasoning {
                    id: "reasoning".into(),
                    summary: vec!["**First heading**\nOriginal analysis paragraph".into()],
                    content: Vec::new(),
                }));
        }
        if refresh {
            app.apply_refreshed_snapshot_thread(
                thread_id,
                AppServerStartedThread {
                    session,
                    turns: vec![turn],
                    blocks_direct_input: false,
                    task_tools_available: false,
                },
                &mut snapshot,
            )
            .await;
            assert!(snapshot.events.is_empty());
        }
        assert!(snapshot.active_reasoning_item.is_some());
        app.replay_thread_snapshot(snapshot, /*resume_restored_queue*/ false);
        if refresh && !refreshed_item_is_partial && !voice_handoff {
            assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains(heading));
        }
        app.chat_widget.handle_server_notification(
            ServerNotification::ReasoningSummaryTextDelta(ReasoningSummaryTextDeltaNotification {
                thread_id: thread_id.to_string(),
                turn_id: "reasoning-turn".into(),
                item_id: "reasoning".into(),
                delta: "\n**Running checks**\nFinal paragraph".into(),
                summary_index: 0,
            }),
            /*replay_kind*/ None,
        );
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Final paragraph"));
        let completed = ServerNotification::ItemCompleted(ItemCompletedNotification::new(thread_id.to_string(), "reasoning-turn".into(), ThreadItemPayload::Reasoning {
                    id: "reasoning".into(),
                    summary: vec![
                        "**First heading**\nOriginal analysis paragraph\n**Running checks**\nFinal paragraph"
                            .into(),
                    ],
                    content: Vec::new(),
                }, /*started_at_ms*/ None, /*completed_at_ms*/ 0));
        let store = &app.threads.thread_event_channels[&thread_id].store;
        store.lock().await.push_notification_ref(&completed);
        assert!(
            store
                .lock()
                .await
                .snapshot()
                .active_reasoning_item
                .is_none()
        );
        app.chat_widget
            .handle_server_notification(completed, /*replay_kind*/ None);
        app.chat_widget.handle_server_notification(
            ServerNotification::ReasoningSummaryTextDelta(ReasoningSummaryTextDeltaNotification {
                thread_id: thread_id.to_string(),
                turn_id: "reasoning-turn".into(),
                item_id: "reasoning".into(),
                delta: "\n**Stale heading**".into(),
                summary_index: 0,
            }),
            /*replay_kind*/ None,
        );
        assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Stale heading"));
        let transcript = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell)
                    if cell
                        .as_any()
                        .is::<crate::history_cell::ReasoningSummaryCell>() =>
                {
                    Some(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)))
                }
                _ => None,
            })
            .collect::<String>();
        insta::allow_duplicates! {
            insta::assert_snapshot!(transcript, @"
            • Original analysis paragraph
              Running checks
              Final paragraph
            ");
        }
    }
}

#[test]
fn buffered_replay_keeps_unfinished_and_unrelated_deltas_in_order() {
    let completion = completed("thread");
    let unfinished = delta("thread", "turn", "unfinished");
    let other_turn = delta("thread", "other-turn", "answer");
    let other_thread = delta("other-thread", "turn", "answer");
    let later_delta = delta("thread", "turn", "answer");
    let mut store = ThreadEventStore::new(/*capacity*/ 16);
    for event in [
        delta("thread", "turn", "answer"),
        unfinished.clone(),
        other_turn.clone(),
        other_thread.clone(),
        completion.clone(),
        later_delta.clone(),
    ] {
        store.push_notification(event);
    }
    let mut events = store.snapshot().events;
    replay_filter::omit_completed_agent_deltas(&mut events);
    let actual = events
        .into_iter()
        .map(|event| match event {
            ThreadBufferedEvent::Notification(notification) => *notification,
            other => panic!("unexpected event: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(vec![
            unfinished,
            other_turn,
            other_thread,
            completion,
            later_delta
        ])
        .unwrap()
    );
    assert_eq!(store.snapshot().events.len(), 6);
}

#[test]
fn evicted_voice_delegation_marker_still_suppresses_private_replay() {
    let mut store = ThreadEventStore::new(/*capacity*/ 2);
    let voice_request = ThreadItemPayload::UserMessage {
        id: "user".into(),
        client_id: None,
        content: vec![codex_app_server_protocol::UserInput::Text {
            text: "<realtime_delegation><input>question</input></realtime_delegation>".into(),
            text_elements: Vec::new(),
        }],
    };
    store.push_notification(ServerNotification::ItemStarted(
        codex_app_server_protocol::ItemStartedNotification::new(
            "thread".into(),
            "voice-turn".into(),
            voice_request.clone(),
            /*started_at_ms*/ 0,
        ),
    ));
    store.push_notification(delta("thread", "voice-turn", "reasoning"));
    let private = ServerNotification::ItemCompleted(ItemCompletedNotification::new(
        "thread".into(),
        "voice-turn".into(),
        ThreadItemPayload::AgentMessage {
            file_environment: None,
            moderation: None,
            id: "reasoning".into(),
            text: "[ANALYSIS] private".into(),
            phase: None,
            memory_citation: None,
            delivery: None,
            questions: None,
            intelligent_ui: None,
        },
        /*started_at_ms*/ None,
        /*completed_at_ms*/ 0,
    ));
    store.push_notification(private.clone());
    assert!(store.snapshot().events.is_empty());
    store.push_notification(delta("thread", "voice-turn", "unfinished"));
    assert!(store.snapshot().events.is_empty());
    assert_eq!(store.snapshot().delegated_turns, vec!["voice-turn"]);
    for notification in [
        ServerNotification::ReasoningSummaryPartAdded(
            codex_app_server_protocol::ReasoningSummaryPartAddedNotification {
                thread_id: "thread".into(),
                turn_id: "voice-turn".into(),
                item_id: "reasoning".into(),
                summary_index: 0,
            },
        ),
        ServerNotification::ReasoningSummaryTextDelta(
            codex_app_server_protocol::ReasoningSummaryTextDeltaNotification {
                thread_id: "thread".into(),
                turn_id: "voice-turn".into(),
                item_id: "reasoning".into(),
                delta: "private summary".into(),
                summary_index: 0,
            },
        ),
        ServerNotification::ReasoningTextDelta(
            codex_app_server_protocol::ReasoningTextDeltaNotification {
                thread_id: "thread".into(),
                turn_id: "voice-turn".into(),
                item_id: "reasoning".into(),
                delta: "private raw reasoning".into(),
                content_index: 0,
            },
        ),
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            "thread".into(),
            "voice-turn".into(),
            ThreadItemPayload::Reasoning {
                id: "reasoning".into(),
                summary: vec!["private summary".into()],
                content: vec!["private raw reasoning".into()],
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        )),
    ] {
        store.push_notification(notification);
        assert!(store.snapshot().events.is_empty());
    }

    let mut resumed = ThreadEventStore::new(/*capacity*/ 1);
    resumed.set_turns(vec![Turn {
        id: "voice-turn".into(),
        client_turn_id: None,
        root_turn_id: None,
        items: vec![ThreadItem::untimed(voice_request)],
        items_view: codex_app_server_protocol::TurnItemsView::Summary,
        status: TurnStatus::InProgress,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    }]);
    resumed.push_notification(delta("thread", "voice-turn", "unfinished"));
    let mut newer = resumed.turns[0].clone();
    newer.id = "newer-turn".into();
    resumed.set_turns(vec![resumed.turns[0].clone(), newer]);
    assert!(resumed.snapshot().events.is_empty());
    resumed.push_notification(delta("thread", "newer-turn", "unfinished"));
    assert!(resumed.snapshot().events.is_empty());
    let mut ordinary = ThreadEventStore::new(/*capacity*/ 2);
    let ServerNotification::ItemCompleted(mut normal) = private else {
        unreachable!()
    };
    normal.turn_id = "normal-turn".into();
    ordinary.push_notification(ServerNotification::ItemCompleted(normal));
    assert_eq!(ordinary.snapshot().events.len(), 1);
}

#[test]
fn saved_voice_turn_suppresses_reasoning_without_hiding_typed_reasoning() {
    let reasoning = ThreadItemPayload::Reasoning {
        id: "reasoning".into(),
        summary: vec!["private summary".into()],
        content: vec!["private raw reasoning".into()],
    };
    let voice_request = ThreadItemPayload::UserMessage {
        id: "voice-request".into(),
        client_id: None,
        content: vec![codex_app_server_protocol::UserInput::Text {
            text: "<realtime_delegation><input>question</input></realtime_delegation>".into(),
            text_elements: Vec::new(),
        }],
    };
    let turn = |id: &str, items| Turn {
        id: id.into(),
        client_turn_id: None,
        root_turn_id: None,
        items,
        items_view: codex_app_server_protocol::TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    let mut store = ThreadEventStore::new(/*capacity*/ 4);
    store.set_turns(vec![
        turn(
            "voice",
            vec![
                ThreadItem::untimed(voice_request.clone()),
                ThreadItem::untimed(reasoning.clone()),
            ],
        ),
        turn("typed", vec![ThreadItem::untimed(reasoning.clone())]),
    ]);
    assert_eq!(
        store.snapshot().turns,
        vec![
            turn("voice", vec![ThreadItem::untimed(voice_request)]),
            turn("typed", vec![ThreadItem::untimed(reasoning)])
        ]
    );
}

#[test]
fn snapshot_keeps_typed_output_before_voice_handoff_in_the_same_turn() {
    let commentary = |id: &str, text: &str| ThreadItemPayload::AgentMessage {
        file_environment: None,
        moderation: None,
        id: id.into(),
        text: text.into(),
        phase: Some(codex_protocol::models::MessagePhase::Commentary),
        questions: None,
        memory_citation: None,
        delivery: None,
        intelligent_ui: None,
    };
    let marker = ThreadItemPayload::UserMessage {
        id: "voice".into(),
        client_id: None,
        content: vec![codex_app_server_protocol::UserInput::Text {
            text: "<realtime_delegation><input>question</input></realtime_delegation>".into(),
            text_elements: Vec::new(),
        }],
    };
    let typed = commentary("typed", "Earlier typed commentary");
    let private = commentary("private", "Later voice-private commentary");
    let mut store = ThreadEventStore::new(/*capacity*/ 8);
    store.set_turns(vec![Turn {
        id: "shared".into(),
        client_turn_id: None,
        root_turn_id: None,
        items: vec![
            ThreadItem::untimed(typed.clone()),
            ThreadItem::untimed(marker.clone()),
            ThreadItem::untimed(private.clone()),
        ],
        items_view: codex_app_server_protocol::TurnItemsView::Full,
        status: TurnStatus::InProgress,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    }]);
    for item in [typed.clone(), marker.clone(), private] {
        store.push_notification(ServerNotification::ItemCompleted(
            ItemCompletedNotification::new(
                "thread".into(),
                "shared".into(),
                item,
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 0,
            ),
        ));
    }
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.turns[0]
            .items
            .iter()
            .map(|entry| &entry.payload)
            .collect::<Vec<_>>(),
        [&typed, &marker]
    );
    let completed = snapshot
        .events
        .into_iter()
        .filter_map(|event| match event {
            ThreadBufferedEvent::Notification(notification) => match *notification {
                ServerNotification::ItemCompleted(item) => Some(item.item.payload),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        completed,
        vec![typed, snapshot.turns[0].items[1].payload.clone()]
    );
}

#[test]
fn snapshot_keeps_typed_item_completed_after_voice_handoff() {
    let typed = ThreadItemPayload::AgentMessage {
        file_environment: None,
        moderation: None,
        id: "typed".into(),
        text: "Typed commentary completed late".into(),
        phase: Some(codex_protocol::models::MessagePhase::Commentary),
        questions: None,
        memory_citation: None,
        delivery: None,
        intelligent_ui: None,
    };
    let private = ThreadItemPayload::AgentMessage {
        file_environment: None,
        moderation: None,
        id: "private".into(),
        text: "Voice-private commentary".into(),
        phase: Some(codex_protocol::models::MessagePhase::Commentary),
        questions: None,
        memory_citation: None,
        delivery: None,
        intelligent_ui: None,
    };
    let marker = ThreadItemPayload::UserMessage {
        id: "voice".into(),
        client_id: None,
        content: vec![codex_app_server_protocol::UserInput::Text {
            text: "<realtime_delegation><input>question</input></realtime_delegation>".into(),
            text_elements: Vec::new(),
        }],
    };
    let mut store = ThreadEventStore::new(/*capacity*/ 8);
    for item in [typed.clone(), marker.clone(), private.clone()] {
        store.push_notification(ServerNotification::ItemStarted(
            codex_app_server_protocol::ItemStartedNotification::new(
                "thread".into(),
                "shared".into(),
                item,
                /*started_at_ms*/ 0,
            ),
        ));
    }
    for item in [typed.clone(), private] {
        store.push_notification(ServerNotification::ItemCompleted(
            ItemCompletedNotification::new(
                "thread".into(),
                "shared".into(),
                item,
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 0,
            ),
        ));
    }
    let visible = store
        .snapshot()
        .events
        .into_iter()
        .filter_map(|event| match event {
            ThreadBufferedEvent::Notification(notification) => match *notification {
                ServerNotification::ItemStarted(n) => Some(n.item.payload),
                ServerNotification::ItemCompleted(n) => Some(n.item.payload),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(visible, vec![typed.clone(), marker, typed]);
}

#[tokio::test]
async fn voice_handoff_replay_keeps_public_reasoning_and_hides_private_reasoning() {
    let thread_id = ThreadId::new();
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut store = ThreadEventStore::new_with_session(
        /*capacity*/ 5,
        test_thread_session(thread_id, app.config.cwd.to_path_buf()),
        vec![test_turn("voice-turn", TurnStatus::InProgress, Vec::new())],
    );
    let reasoning = |id: &str, summary: Vec<String>| ThreadItemPayload::Reasoning {
        id: id.into(),
        summary,
        content: Vec::new(),
    };
    let start = |item| {
        ServerNotification::ItemStarted(ItemStartedNotification::new(
            thread_id.to_string(),
            "voice-turn".into(),
            item,
            /*started_at_ms*/ 0,
        ))
    };
    let public = reasoning("typed", Vec::new());
    store.push_notification(start(public.clone()));
    store.push_notification(ServerNotification::ReasoningSummaryTextDelta(
        ReasoningSummaryTextDeltaNotification {
            thread_id: thread_id.to_string(),
            turn_id: "voice-turn".into(),
            item_id: "typed".into(),
            delta: "**Public progress**".into(),
            summary_index: 0,
        },
    ));
    store.push_notification(ServerNotification::ItemCompleted(
        ItemCompletedNotification::new(
            thread_id.to_string(),
            "voice-turn".into(),
            public,
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        ),
    ));
    store.push_notification(start(ThreadItemPayload::UserMessage {
        id: "user".into(),
        client_id: None,
        content: vec![AppServerUserInput::Text {
            text: "<realtime_delegation><input>question</input></realtime_delegation>".into(),
            text_elements: Vec::new(),
        }],
    }));
    store.push_notification(start(reasoning(
        "private",
        vec!["private after handoff".into()],
    )));
    app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
    let activity = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(activity.contains("Public progress"), "{activity}");
    assert!(!activity.contains("private"), "{activity}");
    let summaries: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell)
                if cell
                    .as_any()
                    .is::<crate::history_cell::ReasoningSummaryCell>() =>
            {
                Some(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)))
            }
            _ => None,
        })
        .collect();
    insta::assert_snapshot!(summaries.join("\n"), @"• Public progress");

    // Force the handoff out of the buffer before checking late private updates.
    store.capacity = 1;
    store.push_notification(delta(&thread_id.to_string(), "voice-turn", "private"));
    let snapshot = store.snapshot();
    assert!(snapshot.events.is_empty());
    assert_eq!(snapshot.delegated_turns, vec!["voice-turn"]);

    let mut app = make_test_app().await;
    let (widget, _sender, mut events, _ops) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    app.bind_thread_view(Some(thread_id));
    app.replace_chat_widget(widget);
    app.replay_thread_snapshot(snapshot, /*resume_restored_queue*/ false);
    app.chat_widget.handle_server_notification(
        ServerNotification::ReasoningSummaryTextDelta(
            codex_app_server_protocol::ReasoningSummaryTextDeltaNotification {
                thread_id: thread_id.to_string(),
                turn_id: "voice-turn".into(),
                item_id: "late-reasoning".into(),
                delta: "private after switch".into(),
                summary_index: 0,
            },
        ),
        /*replay_kind*/ None,
    );
    app.chat_widget.handle_server_notification(
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            thread_id.to_string(),
            "voice-turn".into(),
            ThreadItemPayload::Reasoning {
                id: "late-reasoning".into(),
                summary: vec!["private after switch".into()],
                content: Vec::new(),
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        )),
        /*replay_kind*/ None,
    );
    app.chat_widget.handle_server_notification(
        delta(&thread_id.to_string(), "voice-turn", "private-commentary"),
        /*replay_kind*/ None,
    );
    app.chat_widget.handle_server_notification(
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            thread_id.to_string(),
            "voice-turn".into(),
            ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "private-commentary".into(),
                text: "[COMMENTARY] private after switch".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        )),
        /*replay_kind*/ None,
    );
    while let Ok(event) = events.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            let rendered = cell
                .transcript_lines(/*width*/ 80)
                .into_iter()
                .map(|line| line.to_string())
                .collect::<String>();
            assert!(!rendered.contains("private"), "{rendered}");
        }
    }
}

#[tokio::test]
async fn switching_back_to_a_long_running_turn_preserves_steering() {
    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    let (mut before_switch, _tx, _rx, _ops) = make_chatwidget_manual_with_sender().await;
    let thread_id = ThreadId::new();
    let session = test_thread_session(thread_id, app.config.cwd.to_path_buf());
    before_switch.handle_thread_session(session.clone());
    let mut store = ThreadEventStore::new_with_session(
        /*capacity*/ 1,
        session,
        vec![test_turn("previous", TurnStatus::Completed, Vec::new())],
    );
    let started = ServerNotification::TurnStarted(TurnStartedNotification {
        thread_id: thread_id.to_string(),
        turn: test_turn("running", TurnStatus::InProgress, Vec::new()),
    });
    store.push_notification_ref(&started);
    before_switch.handle_server_notification(started, /*replay_kind*/ None);
    before_switch.apply_external_edit("follow-up".to_string());
    before_switch.handle_key_event(KeyEvent::from(KeyCode::Tab));
    store.input_state = before_switch.capture_thread_input_state();
    store.push_notification(agent_message_delta_notification(
        thread_id, "running", "answer", "Checking",
    ));
    app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ true);

    for text in ["first steer", "second steer"] {
        app.chat_widget.apply_external_edit(text.to_string());
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        let Op::UserTurn { items, .. } = next_user_turn_op(&mut ops) else {
            unreachable!()
        };
        assert_eq!(
            items,
            [UserInput::Text {
                text: text.to_string(),
                text_elements: Vec::new(),
            }]
        );
    }
    insta::assert_snapshot!(
        "steers_after_returning_to_a_running_turn",
        normalize_working_snapshot(render_bottom_popup(&app.chat_widget, /*width*/ 80))
    );
}

#[tokio::test]
async fn buffered_replay_renders_completed_text_without_streaming_again() {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut store = ThreadEventStore::new(/*capacity*/ 16);
    store.push_notification(delta("thread", "turn", "answer"));
    store.push_notification(completed("thread"));
    app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
    let mut lines = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            AppEvent::InsertHistoryCell(cell) => lines.extend(cell.display_lines(/*width*/ 80)),
            AppEvent::StartCommitAnimation | AppEvent::ConsolidateAgentMessage { .. } => {
                panic!("completed replay must not reconstruct a stream")
            }
            _ => {}
        }
    }
    let text = lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(text.trim(), @"
    • Final answer
    ");
}

#[test]
fn buffered_replay_preserves_text_before_interactive_requests() {
    let mut store = ThreadEventStore::new(/*capacity*/ 16);
    store.push_notification(delta("thread", "turn", "answer"));
    store.push_request(
        codex_app_server_protocol::ServerRequest::ToolRequestUserInput {
            request_id: codex_app_server_protocol::RequestId::Integer(1),
            params: codex_app_server_protocol::ToolRequestUserInputParams {
                thread_id: "thread".into(),
                turn_id: "turn".into(),
                item_id: "tool".into(),
                questions: Vec::new(),
                is_blocking: true,
                auto_resolution_ms: None,
            },
        },
    );
    store.push_notification(completed("thread"));
    let mut events = store.snapshot().events;
    let before = format!("{events:?}");
    replay_filter::omit_completed_agent_deltas(&mut events);
    assert_eq!(format!("{events:?}"), before);
}

#[tokio::test]
async fn misalignment_buffered_replay_preserves_input_after_continuation() {
    let (mut app, mut history, _) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.chat_widget
        .set_queue_autosend_suppressed(/*suppressed*/ true);
    app.chat_widget.insert_str("keep queued");
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Tab));
    app.chat_widget
        .restore_user_message_to_composer("keep draft".into());
    let saved_input = app.chat_widget.capture_thread_input_state();
    let error = AppServerTurnError {
        misalignment: None,
        message: "Chat stopped".into(),
        codex_error_info: Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation),
        additional_details: None,
    };
    let failed_turn = Turn {
        error: Some(error.clone()),
        items: vec![ThreadItem::untimed(ThreadItemPayload::McpToolCall {
            environment_id: None,
            id: "tool-call".into(),
            server: "sample".into(),
            tool: "inspect".into(),
            status: codex_app_server_protocol::McpToolCallStatus::InProgress,
            arguments: serde_json::json!({}),
            app_context: None,
            mcp_app_resource_uri: None,
            mcp_app_ui: None,
            plugin_id: None,
            read_only_hint: None,
            result: None,
            error: None,
            duration_ms: None,
        })],
        ..test_turn("failed-turn", TurnStatus::Failed, Vec::new())
    };
    let continued_turn = test_turn("continued-turn", TurnStatus::Completed, Vec::new());
    // Primary resume also replays stored turns without going through the snapshot filter.
    app.chat_widget
        .set_queue_autosend_suppressed(/*suppressed*/ true);
    app.chat_widget.replay_thread_turns(
        vec![failed_turn.clone(), continued_turn.clone()],
        ReplayKind::ResumeInitialMessages,
    );
    let rendered = std::iter::from_fn(|| history.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 80)))
            }
            _ => None,
        })
        .collect::<String>();
    insta::assert_snapshot!("misalignment_replayed_failed_tool", rendered);
    assert!(!app.chat_widget.has_misalignment_policy_violation());
    insta::assert_snapshot!(
        "misalignment_replayed_input",
        normalize_snapshot_paths(render_bottom_popup(&app.chat_widget, /*width*/ 80))
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "keep draft");
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["keep queued".to_string()]
    );
    let events = [
        turn_started_notification(thread_id, "failed-turn"),
        ServerNotification::Error(codex_app_server_protocol::ErrorNotification {
            thread_id: thread_id.to_string(),
            turn_id: "failed-turn".to_string(),
            error,
            will_retry: false,
        }),
        ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: thread_id.to_string(),
            turn: failed_turn.clone(),
        }),
        turn_started_notification(thread_id, "continued-turn"),
        ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: thread_id.to_string(),
            turn: continued_turn,
        }),
    ];
    // Retain the whole stream, only the new turn's delta, or only a post-completion notice.
    for (capacity, event_count) in [(16, 5), (1, 4), (1, 5)] {
        let mut store = ThreadEventStore::new_with_session(
            capacity,
            test_thread_session(thread_id, app.config.cwd.to_path_buf()),
            vec![failed_turn.clone()],
        );
        store.input_state = saved_input.clone();
        for event in &events[..event_count] {
            store.push_notification_ref(event);
        }
        if capacity == 1 {
            store.push_notification(if event_count == 4 {
                delta(&thread_id.to_string(), "continued-turn", "answer")
            } else {
                ServerNotification::Warning(WarningNotification {
                    message: "An unrelated notice".into(),
                    thread_id: Some(thread_id.to_string()),
                })
            });
            assert_eq!(store.buffer.len(), 1);
        }
        app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
        assert!(!app.chat_widget.has_misalignment_policy_violation());
        assert_eq!(app.chat_widget.composer_text_with_pending(), "keep draft");
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            vec!["keep queued".to_string()]
        );
    }
}

#[tokio::test]
async fn misalignment_replay_blocks_when_turn_start_was_evicted() {
    let thread_id = ThreadId::new();
    let error = AppServerTurnError {
        misalignment: None,
        message: "Chat stopped".into(),
        codex_error_info: Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation),
        additional_details: None,
    };
    let previous_turn = test_turn("old-turn", TurnStatus::Completed, Vec::new());
    let failed_turn = Turn {
        error: Some(error.clone()),
        ..test_turn("new-turn", TurnStatus::Failed, Vec::new())
    };
    for (stored_turn, notification) in [
        (
            previous_turn.clone(),
            ServerNotification::Error(codex_app_server_protocol::ErrorNotification {
                thread_id: thread_id.to_string(),
                turn_id: "new-turn".into(),
                error: error.clone(),
                will_retry: false,
            }),
        ),
        (
            previous_turn,
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                thread_id: thread_id.to_string(),
                turn: failed_turn.clone(),
            }),
        ),
        // A settings-operation error has a submission ID, not evidence of a new turn.
        (
            failed_turn,
            ServerNotification::Error(codex_app_server_protocol::ErrorNotification {
                thread_id: thread_id.to_string(),
                turn_id: "settings-update".into(),
                error: AppServerTurnError {
                    codex_error_info: Some(AppServerCodexErrorInfo::BadRequest),
                    ..error
                },
                will_retry: false,
            }),
        ),
    ] {
        for saw_start in [false, true] {
            let mut app = make_test_app().await;
            let mut store = ThreadEventStore::new_with_session(
                /*capacity*/ 1,
                test_thread_session(thread_id, app.config.cwd.to_path_buf()),
                vec![stored_turn.clone()],
            );
            if saw_start {
                store.push_notification(turn_started_notification(thread_id, "new-turn"));
            }
            store.push_notification_ref(&notification);
            assert_eq!(store.buffer.len(), 1);
            app.replay_thread_snapshot(store.snapshot(), /*resume_restored_queue*/ false);
            assert!(app.chat_widget.has_misalignment_policy_violation());
            assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Chat stopped"));
        }
    }
}

#[tokio::test]
async fn foreground_events_keep_arrival_order_beyond_the_replay_capacity() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.threads
        .thread_event_channels
        .insert(thread_id, ThreadEventChannel::new(/*capacity*/ 1));
    app.bind_thread_view(Some(thread_id));
    let expected = ["first", "second", "third"];
    for delta in expected {
        app.enqueue_thread_notification(
            thread_id,
            agent_message_delta_notification(thread_id, "turn", "item", delta),
        )
        .await?;
    }

    let mut received = Vec::new();
    while let Some(event) = app.pop_active_thread_event() {
        let ThreadBufferedEvent::Notification(notification) = event else {
            panic!("expected notification");
        };
        let ServerNotification::AgentMessageDelta(message) = *notification else {
            panic!("expected message delta");
        };
        received.push(message.delta);
    }
    assert_eq!(received, expected);
    Ok(())
}

#[tokio::test]
async fn active_history_batch_is_delivered_without_replay_buffering() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.threads
        .thread_event_channels
        .insert(thread_id, ThreadEventChannel::new(/*capacity*/ 4));
    app.bind_thread_view(Some(thread_id));

    let cursor = codex_message_history::HistoryBatchCursor::new(/*end_offset*/ 1);
    let event = HistoryLookupResponse::Batch {
        cursor,
        log_id: 1,
        entries: vec![HistoryBatchEntryResponse {
            offset: 1,
            entry: Some("history entry".to_string()),
        }],
        next_older_cursor: Some(codex_message_history::HistoryBatchCursor::new(
            /*end_offset*/ 0,
        )),
    };
    app.enqueue_thread_history_entry_response(thread_id, event.clone())
        .await?;

    let channel = app
        .threads
        .thread_event_channels
        .get_mut(&thread_id)
        .expect("missing thread channel");
    assert!(channel.store.lock().await.buffer.is_empty());
    let delivered = app
        .pop_active_thread_event()
        .expect("missing history batch");
    let ThreadBufferedEvent::HistoryEntryResponse(delivered) = delivered else {
        panic!("expected history batch response");
    };
    assert_eq!(delivered, event);

    Ok(())
}
