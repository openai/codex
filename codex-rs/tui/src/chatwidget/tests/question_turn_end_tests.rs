//! Unsubmitted answers belong to their request. Ending a turn never edits the main draft.

use super::*;
use codex_protocol::items::AsyncUserInputQuestion;
use pretty_assertions::assert_eq;

fn questions(chat: &mut ChatWidget, message_id: &str, title: &str) {
    chat.add_async_questions(
        message_id,
        &[AsyncUserInputQuestion {
            title: title.into(),
            options: None,
        }],
    );
}

#[tokio::test]
async fn question_turn_end_never_merges_unsubmitted_text_with_the_main_draft() {
    for draft in ["!echo partial", "/diff", "$tool existing draft"] {
        let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        handle_turn_started(&mut chat, "turn");
        questions(&mut chat, "first", "Which style?");
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.bottom_pane.handle_paste("long answer ".repeat(200));
        assert!(chat.bottom_pane.question_editor().expanded);
        let elements = if draft.starts_with('$') {
            vec![TextElement::new((0..5).into(), Some("$tool".into()))]
        } else {
            Vec::new()
        };
        chat.bottom_pane
            .set_composer_text(draft.into(), elements, Vec::new());
        chat.bottom_pane.set_composer_cursor(/*cursor*/ 0);
        let before = chat.bottom_pane.composer_recovery_snapshot();
        handle_turn_interrupted(&mut chat, "turn");
        assert_eq!(chat.bottom_pane.composer_recovery_snapshot(), before);
        assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 0);
        assert_no_submit_op(&mut ops);
    }
}

#[tokio::test]
async fn question_turn_end_keeps_collapsed_drafts_only_on_success() {
    for status in [AppServerTurnStatus::Completed, AppServerTurnStatus::Failed] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.bottom_pane.set_disable_paste_burst(/*disabled*/ false);
        handle_turn_started(&mut chat, "turn");
        questions(&mut chat, "question", "Which way?");
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        // Leave typing buffered, then collapse before completion.
        for ch in "answer".chars() {
            chat.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
        }
        chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
        for ch in "main".chars() {
            chat.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
        }
        chat.bottom_pane.record_replayed_user_message_history(
            crate::bottom_pane::HistoryEntry::new("earlier prompt".into()),
        );
        chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        chat.handle_key_event(KeyEvent::from(KeyCode::Char('e')));
        if status == AppServerTurnStatus::Failed {
            chat.input_queue
                .queued_user_messages
                .push_back(UserMessage::from("queued prompt").into());
            handle_error(&mut chat, "Turn failed", /*codex_error_info*/ None);
            insta::assert_debug_snapshot!(
                chat.pending_notification.as_ref().map(Notification::display),
                @"None"
            );
            assert!(matches!(ops.try_recv().unwrap(), Op::UserTurn { .. }));
            assert_eq!(
                chat.capture_thread_input_state()
                    .unwrap()
                    .composer
                    .unwrap()
                    .text,
                "main"
            );
        }
        chat.handle_server_notification(
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                thread_id: chat.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                turn: app_server_turn(
                    "turn",
                    status.clone(),
                    /*duration_ms*/ None,
                    (status == AppServerTurnStatus::Failed).then(|| AppServerTurnError {
                        misalignment: None,
                        message: "Turn failed".into(),
                        codex_error_info: None,
                        additional_details: None,
                    }),
                ),
            }),
            /*replay_kind*/ None,
        );
        assert_eq!(chat.bottom_pane.composer_text(), "earlier prompt");
        assert!(!chat.bottom_pane.no_modal_or_popup_active());
        chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
        if status == AppServerTurnStatus::Completed {
            assert_eq!(chat.bottom_pane.composer_text(), "main");
            assert!(!chat.bottom_pane.question_editor().expanded);
            chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
            assert!(render_bottom_popup(&chat, /*width*/ 80).contains("answer"));
        } else {
            assert_main_draft_without_questions(&mut chat, "main");
        }
        assert!(ops.try_recv().is_err());
    }
}

#[tokio::test]
async fn question_turn_end_interrupt_restores_only_queued_input_and_main_draft() {
    enum MainInput {
        HistoryAccept,
        HistoryCancel,
        BufferedTyping,
    }
    for main_input in [
        MainInput::HistoryAccept,
        MainInput::HistoryCancel,
        MainInput::BufferedTyping,
    ] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        handle_turn_started(&mut chat, "turn");
        chat.bottom_pane.set_disable_paste_burst(/*disabled*/ false);
        chat.bottom_pane
            .set_composer_text("main draft".into(), Vec::new(), Vec::new());
        questions(&mut chat, "question", "Which way?");
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.bottom_pane.handle_paste("answer".into());
        chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
        let main_draft = match main_input {
            MainInput::HistoryAccept | MainInput::HistoryCancel => {
                chat.bottom_pane.record_replayed_user_message_history(
                    crate::bottom_pane::HistoryEntry::new("earlier prompt".into()),
                );
                chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
                chat.handle_key_event(KeyEvent::from(KeyCode::Char('e')));
                assert_eq!(chat.bottom_pane.composer_text(), "earlier prompt");
                if matches!(main_input, MainInput::HistoryAccept) {
                    "earlier prompt"
                } else {
                    "main draft"
                }
            }
            MainInput::BufferedTyping => {
                chat.handle_key_event(KeyEvent::from(KeyCode::Char('+')));
                "main draft+"
            }
        };
        chat.input_queue
            .queued_user_messages
            .push_back(UserMessage::from("queued prompt").into());
        chat.input_queue
            .pending_steers
            .push_back(pending_steer("pending steer"));
        handle_turn_interrupted(&mut chat, "turn");
        if !matches!(main_input, MainInput::BufferedTyping) {
            assert_eq!(chat.bottom_pane.composer_text(), "earlier prompt");
            assert!(!chat.bottom_pane.no_modal_or_popup_active());
            assert_eq!(
                chat.capture_thread_input_state()
                    .unwrap()
                    .composer
                    .unwrap()
                    .text,
                "pending steer\nqueued prompt\nmain draft"
            );
            // A query miss and unsuccessful Enter must retain both the search and the prompt.
            chat.handle_key_event(KeyEvent::from(KeyCode::Char('z')));
            chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
            assert!(!chat.bottom_pane.no_modal_or_popup_active());
            assert_eq!(chat.bottom_pane.composer_text(), "main draft");
            chat.handle_key_event(KeyEvent::from(KeyCode::Backspace));
            if matches!(main_input, MainInput::HistoryAccept) {
                insta::assert_snapshot!(
                    "question_turn_end_keeps_history_search",
                    normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
                );
            }
            chat.handle_key_event(match main_input {
                MainInput::HistoryAccept => KeyEvent::from(KeyCode::Enter),
                _ => KeyEvent::from(KeyCode::Esc),
            });
        }
        if matches!(main_input, MainInput::HistoryAccept) {
            assert_main_draft_without_questions(&mut chat, "earlier prompt");
        } else {
            assert_main_draft_without_questions(
                &mut chat,
                &format!("pending steer\nqueued prompt\n{main_draft}"),
            );
        }
        assert!(!chat.has_queued_follow_up_messages());
        assert!(ops.try_recv().is_err());
    }
}

fn assert_main_draft_without_questions(chat: &mut ChatWidget, text: &str) {
    assert_eq!(
        (
            chat.bottom_pane.composer_text(),
            chat.bottom_pane.question_editor().unanswered_count()
        ),
        (text.into(), 0)
    );
}

#[tokio::test]
async fn only_a_terminal_error_for_the_replayed_turn_retires_its_draft() {
    let rejected = CodexErrorInfo::ActiveTurnNotSteerable {
        turn_kind: NonSteerableTurnKind::Compact,
    };
    for (turn_id, will_retry, codex_error_info, keep) in [
        ("older", false, None, true),
        ("current", true, None, true),
        ("current", false, Some(rejected), true),
        ("current", false, None, false),
    ] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        let id = ThreadId::new();
        chat.thread_id = Some(id);
        chat.replay_thread_turns(
            vec![app_server_turn(
                "current",
                AppServerTurnStatus::InProgress,
                /*duration_ms*/ None,
                /*error*/ None,
            )],
            ReplayKind::ThreadSnapshot,
        );
        questions(&mut chat, "request", "Which way?");
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.handle_paste("North".into());
        let saved = chat.capture_questions();
        chat.bottom_pane.clear_pending_questions();
        // A bounded buffer may be all that remains of this turn after reconstruction.
        chat.turn_lifecycle.reset_thread();
        chat.seed_question_owner(saved.as_ref());
        if codex_error_info.is_some() {
            // A buffered start can precede a rejection without a matching local steer.
            chat.handle_server_notification(
                ServerNotification::TurnStarted(TurnStartedNotification {
                    thread_id: id.to_string(),
                    turn: app_server_turn(
                        "current",
                        AppServerTurnStatus::InProgress,
                        /*duration_ms*/ None,
                        /*error*/ None,
                    ),
                }),
                Some(ReplayKind::ThreadSnapshot),
            );
        }
        chat.handle_server_notification(
            ServerNotification::Error(ErrorNotification {
                thread_id: id.to_string(),
                turn_id: turn_id.into(),
                will_retry,
                error: AppServerTurnError {
                    message: "Connection lost".into(),
                    codex_error_info,
                    additional_details: None,
                    misalignment: None,
                },
            }),
            Some(ReplayKind::ThreadSnapshot),
        );
        chat.restore_replayed_questions(saved);
        assert_eq!(chat.needs_question_answer_history(), keep);
        assert_eq!(
            render_bottom_popup(&chat, /*width*/ 80).contains("North"),
            keep
        );
        assert_no_submit_op(&mut ops);
    }
}

#[tokio::test]
async fn older_completion_cannot_displace_an_active_or_completed_question_draft() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let id = ThreadId::new();
    chat.thread_id = Some(id);
    chat.replay_thread_turns(
        vec![app_server_turn(
            "current",
            AppServerTurnStatus::InProgress,
            /*duration_ms*/ None,
            /*error*/ None,
        )],
        ReplayKind::ThreadSnapshot,
    );
    questions(&mut chat, "request", "Which way?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_paste("North".into());
    for turn in ["older", "current", "oldest"] {
        let saved = chat.capture_questions();
        chat.bottom_pane.clear_pending_questions();
        chat.handle_server_notification(
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                thread_id: id.to_string(),
                turn: app_server_turn(
                    turn,
                    AppServerTurnStatus::Completed,
                    /*duration_ms*/ None,
                    /*error*/ None,
                ),
            }),
            Some(ReplayKind::ThreadSnapshot),
        );
        chat.restore_replayed_questions(saved);
        assert!(
            render_bottom_popup(&chat, /*width*/ 80).contains("North"),
            "{turn}"
        );
    }
    assert_no_submit_op(&mut ops);
}

#[tokio::test]
async fn delayed_live_failure_or_interruption_leaves_the_current_question_alone() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let id = ThreadId::new();
    chat.thread_id = Some(id);
    handle_turn_started(&mut chat, "current");
    questions(&mut chat, "request", "Which way?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_paste("North".into());
    for status in [
        AppServerTurnStatus::Interrupted,
        AppServerTurnStatus::Failed,
    ] {
        chat.handle_server_notification(
            ServerNotification::TurnCompleted(TurnCompletedNotification {
                thread_id: id.to_string(),
                turn: app_server_turn(
                    "older",
                    status.clone(),
                    /*duration_ms*/ None,
                    (status == AppServerTurnStatus::Failed).then(|| AppServerTurnError {
                        message: "Turn failed".into(),
                        codex_error_info: None,
                        additional_details: None,
                        misalignment: None,
                    }),
                ),
            }),
            /*replay_kind*/ None,
        );
        assert!(
            render_bottom_popup(&chat, /*width*/ 80).contains("North"),
            "{status:?}"
        );
    }
    assert_no_submit_op(&mut ops);
}

#[tokio::test]
async fn replayed_idle_preserves_question_draft_until_completion() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let id = ThreadId::new();
    chat.thread_id = Some(id);
    handle_turn_started(&mut chat, "turn");
    questions(&mut chat, "request", "Which way?");
    questions(&mut chat, "untouched", "When?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_paste("North".into());
    let saved = chat.capture_questions();
    let (mut chat, _events, mut replay_ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(id);
    chat.replay_thread_turns(
        vec![app_server_turn(
            "turn",
            AppServerTurnStatus::InProgress,
            /*duration_ms*/ None,
            /*error*/ None,
        )],
        ReplayKind::ThreadSnapshot,
    );
    chat.handle_server_notification(
        ServerNotification::ThreadStatusChanged(
            codex_app_server_protocol::ThreadStatusChangedNotification {
                thread_id: id.to_string(),
                status: codex_app_server_protocol::ThreadStatus::Idle,
            },
        ),
        Some(ReplayKind::ThreadSnapshot),
    );
    assert!(!chat.is_agent_turn_running());
    chat.restore_replayed_questions(saved);
    assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 2);
    handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
    assert_eq!(chat.bottom_pane.question_editor().unanswered_count(), 1);
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("North"));
    assert_no_submit_op(&mut ops);
    assert_no_submit_op(&mut replay_ops);
}

#[tokio::test]
async fn completed_question_keeps_drafted_request_in_place_until_superseded() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn");
    chat.bottom_pane.handle_paste("unrelated prompt".into());
    questions(&mut chat, "before", "Unrelated?");
    chat.add_async_questions(
        "request",
        &["Which way?", "Anything else?"].map(|title| AsyncUserInputQuestion {
            title: title.into(),
            options: None,
        }),
    );
    let next = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    chat.handle_key_event(next);
    chat.handle_key_event(next);
    chat.handle_paste("North".into());
    chat.handle_key_event(next);
    handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
    assert_no_submit_op(&mut ops);
    assert_eq!(chat.bottom_pane.composer_text(), "unrelated prompt");
    assert!(chat.bottom_pane.question_editor().expanded);
    let panel = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        panel.contains("2 of 2") && panel.contains("Anything else?"),
        "{panel}"
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
    insta::assert_snapshot!(
        "draft_after_completion",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    handle_turn_started(&mut chat, "new");
    assert_main_draft_without_questions(&mut chat, "unrelated prompt");
}

#[tokio::test]
async fn question_completion_requires_redraw_before_next_becomes_send() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn");
    questions(&mut chat, "started", "When?");
    questions(&mut chat, "untouched", "Where?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_paste("Tomorrow".into());
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("enter next"));
    handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
    chat.handle_key_event(KeyCode::Enter.into());
    assert_no_submit_op(&mut ops);
    let panel = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        panel.contains("Tomorrow") && panel.contains("enter send"),
        "{panel}"
    );
    assert!(chat.bottom_pane.composer_text().is_empty());
}

#[tokio::test]
async fn completed_question_still_submits_a_tagged_reply() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn");
    questions(&mut chat, "request", "Which way?");
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_key_event(KeyCode::Char('N').into());
    handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
    assert_no_submit_op(&mut ops);
    chat.handle_key_event(KeyCode::Enter.into());
    let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
        panic!("expected answer")
    };
    assert_eq!(
        crate::async_question_reply::parse_input(&items).unwrap(),
        vec![crate::async_question_reply::AsyncQuestionReply {
            question_item_id: r#"["request_user_input_async","request",0]"#.into(),
            question: "Which way?".into(),
            answer: "N".into()
        }]
    );
}
